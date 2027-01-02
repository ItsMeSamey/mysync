#!/usr/bin/env python3
"""Build a normal Linux release bundle; never install or invoke privileged helpers."""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import tarfile

ROOT = Path(__file__).resolve().parents[1]
FORMAT = "centeral.linux-release.v1"
HELPER_FORMAT = "centeral.linux-vpn-helper.v1"
POLICIES = ("com.smallthingz.centeral.vpn.policy", "com.smallthingz.centeral.vpn-client.policy")
INSTALL_PATHS = {
    "libexec/centeral-vpn-helper": ("/usr/libexec/centeral-vpn-helper", 0o755),
    **{f"polkit/{name}": (f"/usr/share/polkit-1/actions/{name}", 0o644) for name in POLICIES},
}


def regular(path: Path) -> None:
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError(f"Expected a regular non-symlink file: {path}")


def digest(path: Path) -> str:
    regular(path)
    value = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            value.update(block)
    return value.hexdigest()


def copy(source: Path, destination: Path, mode: int = 0o644, *, elf_target: str | None = None) -> None:
    regular(source)
    destination.parent.mkdir(parents=True, exist_ok=True)
    with source.open("rb") as src:
        header = b""
        if elf_target is not None:
            # Read once from the stream we actually stage. Both GNU targets are ELF64 LE;
            # release binaries can be position independent (ET_DYN) or ET_EXEC.
            machine = {"x86_64-unknown-linux-gnu": 62, "aarch64-unknown-linux-gnu": 183}[elf_target]
            header = src.read(64)
            if (len(header) != 64 or header[:7] != b"\x7fELF\x02\x01\x01"
                    or int.from_bytes(header[16:18], "little") not in (2, 3)
                    or int.from_bytes(header[18:20], "little") != machine
                    or int.from_bytes(header[20:24], "little") != 1
                    or int.from_bytes(header[52:54], "little") != 64):
                raise ValueError(f"{source.name}: expected a {elf_target} executable ELF header")
        with destination.open("xb") as dst:
            if header:
                dst.write(header)
            shutil.copyfileobj(src, dst, 1024 * 1024)
    destination.chmod(mode)


def cargo(arguments: list[str], env: dict[str, str], *, capture: bool = False):
    return subprocess.run(["cargo", *arguments], cwd=ROOT, env=env, check=True,
                          text=True, stdout=subprocess.PIPE if capture else None)


def dependency_enabled(package: dict, node: dict, dependency: dict, resolved_package: dict) -> bool:
    """Resolve optional-edge activation; weak dep?/feature does not enable dep."""
    kinds = {(item["kind"], item["target"]) for item in dependency["dep_kinds"]}
    if any(kind not in (None, "build", "dev") for kind, _ in kinds):
        raise ValueError("Unknown resolved dependency kind")
    kinds = {(kind, target) for kind, target in kinds if kind != "dev"}
    if not kinds:
        return False
    features = package.get("features", {})
    aliases = {(item.get("rename") or item["name"]).replace("-", "_")
               for item in package["dependencies"]}
    pending = list(node.get("features", []))
    visited: set[str] = set()
    activated: set[str] = set()
    while pending:
        feature = pending.pop()
        if feature in visited:
            continue
        visited.add(feature)
        if feature.startswith("dep:"):
            activated.add(feature[4:].replace("-", "_"))
        elif "/" in feature:
            name, _ = feature.split("/", 1)
            if not name.endswith("?"):
                activated.add(name.replace("-", "_"))
        else:
            if feature not in features:
                raise ValueError(f"Unknown resolved feature: {package['name']}::{feature}")
            pending.extend(features[feature])
    if not activated <= aliases:
        raise ValueError(f"Unknown activated dependency: {package['name']}")
    name = dependency["name"].replace("-", "_")
    declarations = [item for item in package["dependencies"]
                    if item["name"] == resolved_package["name"]
                    and (item.get("rename") is None or item["rename"].replace("-", "_") == name)
                    and (item["kind"], item["target"]) in kinds]
    if not declarations:
        raise ValueError(f"Resolved dependency has no matching declaration: {package['name']}::{name}")
    return any(not item["optional"] or
               (item.get("rename") or item["name"]).replace("-", "_") in activated
               for item in declarations)


def declared_license_supplement(package: dict, directory: Path) -> tuple[set[Path], dict]:
    """Supply licenses only for explicitly reviewed, fingerprinted published crates."""
    reviewed = {
        ("hypercore_schema", "0.2.0"): "7519b7c26e35dd5f88207781add3fe3fb40c6ed3a4ca2213d2d8f72711487916",
        ("winapi-x86_64-pc-windows-gnu", "0.4.0"): "517c6e8d2e72d10636bb9de7f1bbbb9b218f420b6ffd888376886298eb0696be",
    }
    name, version = package["name"], package["version"]
    expected_source = "registry+https://github.com/rust-lang/crates.io-index"
    if ((name, version) not in reviewed or package.get("source") != expected_source
        or package["id"] != f"{expected_source}#{name}@{version}"):
        return set(), {}
    supplement = ROOT / "third_party" / f"{name}-{version}"
    provenance = supplement / "PACKAGE-NOTICE.json"
    if digest(provenance) != reviewed[(name, version)]:
        raise ValueError("Declared-license supplement provenance changed")
    note = json.loads(provenance.read_text())
    if (package.get("license") != note["declared_license"]
        or package.get("repository") != note["repository_declared"]
        or package.get("authors") != note["authors_declared"]):
        raise ValueError("Declared-license supplement package declaration mismatch")
    # Metadata omits checksums. Accept only this reviewed Cargo-generated record,
    # not arbitrary TOML syntax: changed layout/dependencies also require review.
    # This fingerprint check keeps packaging independent of Python 3.11's tomllib.
    blocks = ("\n" + (ROOT / "Cargo.lock").read_text()).split("\n[[package]]\n")[1:]
    matches = [block for block in blocks if block.startswith(f'name = "{name}"\n')]
    if len(matches) != 1:
        raise ValueError("Declared-license supplement requires one generated package record")
    entry = "[[package]]\n" + matches[0].rstrip("\n") + "\n"
    if (hashlib.sha256(entry.encode()).hexdigest() != note["cargo_generated_package_entry_sha256"]
        or f'checksum = "{note["registry_checksum"]}"' not in entry.splitlines()):
        raise ValueError("Declared-license supplement registry checksum or package record mismatch")
    for source_name, expected in note["source_fingerprints"].items():
        if digest(directory / source_name) != expected:
            raise ValueError(f"Declared-license supplement source mismatch: {source_name}")
    if name == "winapi-x86_64-pc-windows-gnu":
        licenses = set()
        for filename, evidence in note["upstream_license_files"].items():
            license_text = supplement / filename
            if digest(license_text) != evidence["sha256"]:
                raise ValueError("Upstream license supplement text changed")
            licenses.add(license_text)
        # These published files retain the original author and copyright comments.
        return licenses | {provenance, directory / "Cargo.toml.orig", directory / "build.rs",
                           directory / "src/lib.rs"}, {"license_provenance": note}
    license_text = supplement / "LICENSE-APACHE-2.0.txt"
    if digest(license_text) != note["canonical_license"]["sha256"]:
        raise ValueError("Declared-license supplement canonical text changed")
    return {license_text, provenance, directory / "Cargo.toml.orig", directory / "README.md",
            directory / "CHANGELOG.md"}, {
        "selected_distribution_license": note["selected_distribution_license"],
        "license_provenance": note,
    }


NOTICE_CATALOG = ROOT / "third_party" / "linux-registry-notices" / "catalog.json"


def locked_registry_notices(package: dict, directory: Path) -> tuple[set[Path], dict]:
    source = "registry+https://github.com/rust-lang/crates.io-index"
    name, version = package["name"], package["version"]
    if package.get("source") != source or package["id"] != f"{source}#{name}@{version}":
        return set(), {}
    if digest(NOTICE_CATALOG) != "a7d29f74988501faef7328e231038a279da0835e621e7ff63b2d6a73060a75d3":
        raise ValueError("Registry notice catalog digest mismatch")
    note = json.loads(NOTICE_CATALOG.read_text()).get(f"{name}@{version}")
    if note is None:
        return set(), {}
    fields = {"license": "declared_license", "repository": "repository_declared",
              "homepage": "homepage_declared", "authors": "authors_declared"}
    if any(package.get(key) != note[field] for key, field in fields.items()):
        raise ValueError("Registry notice declaration mismatch")
    blocks = ("\n" + (ROOT / "Cargo.lock").read_text()).split("\n[[package]]\n")[1:]
    prefix = f'name = "{name}"\nversion = "{version}"\nsource = "{source}"\n'
    entries = [entry for entry in blocks if entry.startswith(prefix)]
    if len(entries) != 1 or f'checksum = "{note["registry_checksum"]}"' not in entries[0].splitlines():
        raise ValueError("Registry notice lock record mismatch")
    for filename, expected in {**note["source_fingerprints"], **note["published_notices"]}.items():
        if digest(directory / filename) != expected:
            raise ValueError(f"Registry notice package fingerprint mismatch: {filename}")
    files = set()
    for item in note["files"]:
        path = NOTICE_CATALOG.parent / item["path"]
        if digest(path) != item["sha256"]:
            raise ValueError(f"Registry notice text mismatch: {path.name}")
        files.add(path)
    return files, {"license_provenance": note}


def notice_files(directory: Path, prefixes: tuple[str, ...]) -> set[Path]:
    """Discover actual root files without changing their original names or bytes."""
    return {item for item in directory.glob("*")
            if item.name.upper().startswith(prefixes) and item.is_file()}


# Explicit project boundaries: imported crates never inherit the application license.
FIRST_PARTY_MANIFESTS = {
    "Cargo.toml": ("centeral", "."),
    **{f"crates/{name}/Cargo.toml": (name, ".") for name in (
        "centeral-android-bridge", "centeral-core", "centeral-sdk", "centeral-streaming",
        "centeral-vpn-windows-adapter", "centeral-vpn", "pretty-hash", "rocksdb-background", "mysync-client", "mysync-operation-codec",
    )},
    "crates/centeral-vpn/windows-peer/Cargo.toml": ("centeral-vpn-windows-peer", "."),
    "../centeralsync/Cargo.toml": ("centeralsync", "../centeralsync"),
    "../centeralsync/crates/centeralsync-core/Cargo.toml": ("centeralsync-core", "../centeralsync"),
    "../centeralssh/Cargo.toml": ("centeralssh", "../centeralssh"),
    **{f"../centeralssh/crates/{name}/Cargo.toml": (name, "../centeralssh") for name in (
        "centeralssh-core", "centeralssh-host-jni", "centeralssh-host",
    )},
}


def shared_component_notices(package: dict) -> tuple[set[Path], set[Path]]:
    """Map declared local components to their own repository's exact notice texts."""
    if package.get("source") is not None:
        return set(), set()
    relative = Path(os.path.relpath(Path(package["manifest_path"]).resolve(), ROOT.resolve())).as_posix()
    first_party = FIRST_PARTY_MANIFESTS.get(relative)
    if first_party:
        name, repository = first_party
        # MySync's current first-party license is MIT. Separate companion
        # repositories retain their own exact declarations and notice text.
        expected_license = "MIT" if repository == "." else "GPL-3.0-only"
        if package["name"] != name or package.get("license") != expected_license:
            raise ValueError(f"First-party notice declaration mismatch: {relative}")
        root = (ROOT / repository).resolve()
        return {root / "LICENSE"}, {root / "NOTICE"}
    # This nested imported component retains its upstream libudx grant.
    if relative == "crates/peeroxide/libudx/windows-unicast/Cargo.toml":
        if package["name"] != "libudx-windows-unicast" or package.get("license") != "MIT OR Apache-2.0":
            raise ValueError("Imported libudx notice declaration mismatch")
        root = ROOT / "crates/peeroxide/libudx"
        return {root / "LICENSE-MIT", root / "LICENSE-APACHE"}, notice_files(root, ("NOTICE", "COPYRIGHT"))
    return set(), set()


UI_SCREEN = "smallthingz-centeral-stop-review"
UI_ADAPTER = "native-ui-iced"
UI_PANEL = "native-ui-panel-layout"
UI_COMPONENT_REV = "7ca2c7e2e4533c0b08be17f519d866753c8a1ecd"
UI_NATIVE_REV = "62be19ef4e5f7addbd4588a145bfa591b7ee0400"
UI_COMPONENT_HASH = "ed4ed6bed78b2996312335565a0aaec82301e10c3821ce0309ecc72a47d5b652"
UI_NATIVE_HASH = "c75ecc2beb9414900741937a67182798d9a2aa3ab62e9da98a47a2653e7b192e"

_UI_COMPONENT_URL = "https://github.com/SmallThingz/native-ui-components.git"
_UI_NATIVE_URL = "https://github.com/SmallThingz/native-ui.git"
_UI_DIR = {UI_SCREEN: "app/centeral/linux", UI_ADAPTER: "adapters/iced", UI_PANEL: "crates/native-ui-panel-layout"}
_UI_FILES = {UI_SCREEN: ("Cargo.toml", "stop_review.rs", "overview.rs", "dashboard_shell.rs", "devices_home.rs", "welcome.rs", "pane_selector.rs", "apps_management.rs", "app_services.rs"),
             UI_ADAPTER: ("Cargo.toml", "Cargo.lock", "src/lib.rs", "tests/review_panel.rs"),
             UI_PANEL: ("Cargo.toml", "src/lib.rs")}
# The full components NOTICE references GPL text for other Reverb material.
# Neither that text nor the toolkit's MIT grant changes these crates' declarations.
_COMPONENT_GRANTS = ("LICENSE", "NOTICE", "LICENSES/GPL-3.0.txt")
_NATIVE_GRANTS = ("LICENSE-APACHE", "LICENSE-MIT")


def canonical_ui_notices(package: dict) -> set[Path] | None:
    """Bind the selected Git packages to their own physical sources and verbatim grants."""
    name, source = package["name"], package.get("source")
    if name not in _UI_DIR:
        if source in {f"git+{url}?rev={rev}#{rev}" for url, rev in (
                (_UI_COMPONENT_URL, UI_COMPONENT_REV), (_UI_NATIVE_URL, UI_NATIVE_REV))}:
            raise ValueError(f"Unexpected canonical UI package: {name}")
        return None
    if name == UI_SCREEN:
        rev, url, version, checksum = UI_COMPONENT_REV, _UI_COMPONENT_URL, "0.1.0", UI_COMPONENT_HASH
        names, grants, extra = (UI_SCREEN,), _COMPONENT_GRANTS, ()
    else:
        rev, url, version, checksum = UI_NATIVE_REV, _UI_NATIVE_URL, "0.5.1", UI_NATIVE_HASH
        names, grants, extra = (UI_ADAPTER, UI_PANEL), _NATIVE_GRANTS, ("Cargo.toml",)
    if (source != f"git+{url}?rev={rev}#{rev}" or package.get("version") != version
            or package.get("license") != "Apache-2.0" or package.get("license_file") is not None):
        raise ValueError(f"Canonical UI origin mismatch: {name}")
    manifest = Path(package["manifest_path"])
    suffix = Path(_UI_DIR[name]) / "Cargo.toml"
    if manifest.parts[-len(suffix.parts):] != suffix.parts or manifest != manifest.resolve(strict=True):
        raise ValueError(f"Wrong canonical UI manifest: {manifest}")
    root = manifest.parents[len(suffix.parts) - 1]
    env = dict(PATH=os.defpath, LC_ALL="C", GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL="",
               GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_NO_REPLACE_OBJECTS="1",
               GIT_OPTIONAL_LOCKS="0", GIT_TERMINAL_PROMPT="0")
    try:
        head = subprocess.check_output(["git", "-C", root, "rev-parse", "--show-toplevel", "HEAD"],
                                       env=env, timeout=15, stderr=subprocess.PIPE)
    except (OSError, subprocess.SubprocessError) as exc:
        raise ValueError(f"Unverified canonical UI checkout: {root}") from exc
    if head != os.fsencode(root) + b"\n" + rev.encode("ascii") + b"\n":
        raise ValueError(f"Wrong canonical UI checkout: {root}")
    files = {root / n for n in grants + extra}
    for member in names:
        directory = root / _UI_DIR[member]
        expected = {directory / n for n in _UI_FILES[member]}
        dirs = {ancestor for p in expected for ancestor in p.parents if ancestor.is_relative_to(directory)}
        if (directory.resolve(strict=True) != directory or
                set(directory.rglob("*")) != (expected | dirs) - {directory}):
            raise ValueError(f"Changed canonical UI package contents: {directory}")
        files.update(expected)
    fingerprint = hashlib.sha256()
    for p in sorted(files, key=lambda f: f.relative_to(root).as_posix()):
        if p != p.resolve(strict=True) or not stat.S_ISREG(p.lstat().st_mode) or p.lstat().st_mode & 0o111:
            raise ValueError(f"Invalid canonical UI file: {p}")
        fingerprint.update(p.relative_to(root).as_posix().encode() + b"\0" + bytes.fromhex(digest(p)))
    if fingerprint.hexdigest() != checksum:
        raise ValueError(f"Changed canonical UI sources or grants: {name}")
    return {root / n for n in grants}


def canonical_ui_graph(packages: dict, selected: set, edges: dict, desktop_roots: set) -> None:
    """Validate the selected desktop presentation chain; never enroll an idle lock entry."""
    ui_names = {UI_SCREEN, UI_ADAPTER, UI_PANEL}
    rows = {k: packages[k] for k in selected if packages[k]["name"] in ui_names}
    by_name = {row["name"]: key for key, row in rows.items()}
    if len(desktop_roots) != 1 or len(rows) != 3 or set(by_name) != ui_names:
        raise ValueError("Incomplete or unexpected desktop UI graph")
    root, = desktop_roots
    screen, adapter, panel = (by_name[n] for n in (UI_SCREEN, UI_ADAPTER, UI_PANEL))

    if (packages[root].get("source") is not None or packages[root]["manifest_path"] != str(ROOT / "Cargo.toml")
            or Path(packages[adapter]["manifest_path"]).parents[2] != Path(packages[panel]["manifest_path"]).parents[2]):
        raise ValueError("Unexpected desktop UI source roots")

    def iced_id(name, version):
        matches = [k for k in selected if packages[k]["name"] == name]
        if len(matches) != 1:
            raise ValueError(f"Ambiguous desktop UI registry edge: {name}")
        key, = matches
        if (packages[key]["version"], packages[key]["source"]) != (
                version, "registry+https://github.com/rust-lang/crates.io-index"):
            raise ValueError(f"Unexpected desktop UI registry identity: {name}")
        return key

    core, widget = iced_id("iced_core", "0.14.0"), iced_id("iced_widget", "0.14.2")
    if (edges[root] & rows.keys() != {screen} or edges[screen] != {core, widget, adapter}
            or edges[adapter] != {core, panel} or edges[panel]):
        raise ValueError("Unexpected desktop UI dependency chain")


def package_dependency_notices(metadata: dict, output: Path, *,
                               root_packages: tuple[str, ...] | None = None, require_desktop_ui: bool = False,
                               local_package: bool = False, content_addressed: bool = False) -> None:
    """Copy source notices and narrowly pinned declared-license supplements for the graph."""
    packages = {item["id"]: item for item in metadata["packages"]}
    nodes = {item["id"]: item for item in metadata["resolve"]["nodes"]}
    names = {"centeral", "centeral-vpn"} if root_packages is None else set(root_packages)
    pending = [key for key, value in packages.items() if value["name"] in names]
    if root_packages is not None and (
        not names or len(names) != len(root_packages)
        or any(sum(package["name"] == name for package in packages.values()) != 1 for name in names)
    ):
        raise ValueError("Explicit notice roots must each resolve to exactly one package")
    selected: set[str] = set()
    roots = set(pending)
    while pending:
        key = pending.pop()
        if key in selected:
            continue
        selected.add(key)
        pending.extend(dep["pkg"] for dep in nodes[key]["deps"]
                       if dependency_enabled(packages[key], nodes[key], dep, packages[dep["pkg"]]))
    desktop = {k for k in roots if packages[k]["name"] == "centeral" and "desktop" in nodes[k].get("features", ())}
    # The shared collector also serves target-filtered Windows/macOS and helper builds.
    ui = {k for k in selected if packages[k]["name"] in (UI_SCREEN, UI_ADAPTER, UI_PANEL)}
    if require_desktop_ui or desktop or ui:
        # A build dependency is attributable, but cannot supply a screen's runtime edge.
        normal = {}
        for key in desktop | ui:
            normal[key] = set()
            for dep in nodes[key]["deps"]:
                kinds = [item for item in dep["dep_kinds"] if item["kind"] is None]
                if kinds and dependency_enabled(packages[key], nodes[key], {**dep, "dep_kinds": kinds},
                                                packages[dep["pkg"]]):
                    normal[key].add(dep["pkg"])
        canonical_ui_graph(packages, selected, normal, desktop)
    package_selected_dependency_notices([packages[key] for key in sorted(selected)], output,
                                        local_package=local_package, content_addressed=content_addressed)


def package_selected_dependency_notices(packages: list[dict], output: Path, *, content_addressed: bool = False,
                                        local_package: bool = False) -> None:
    """Write notices for an already selected set of Cargo package identities."""
    index = []
    for package in sorted(packages, key=lambda item: item["id"]):
        key = package["id"]
        directory = Path(package["manifest_path"]).parent
        candidates = canonical_ui_notices(package)
        supplement_metadata = {}
        if candidates is None:
            licenses: set[Path] = set()
            declared = package.get("license_file")
            if declared:
                declared_path = Path(declared)
                licenses.add(declared_path if declared_path.is_absolute() else directory / declared_path)
            licenses.update(notice_files(directory, ("LICENSE", "LICENCE", "COPYING")))
            shared_licenses, shared_notices = shared_component_notices(package)
            if shared_licenses:
                licenses = shared_licenses
            # No generic ancestor fallback: an import without local texts must supply
            # its own upstream notices, never the first-party license or legacy root pair.
            if not licenses:
                licenses, supplement_metadata = declared_license_supplement(package, directory)
            if not licenses:
                licenses, supplement_metadata = locked_registry_notices(package, directory)
            if not licenses:
                raise ValueError(f"No actual license file found for {package['name']} {package['version']}; supply its upstream license before packaging")
            # Attribution alone does not replace a license, but must travel with it.
            candidates = licenses | shared_notices | notice_files(directory, ("NOTICE", "COPYRIGHT"))
        # The explicit private-owner profile waives only this project's own
        # MIT license copy. Never infer ownership from an MIT expression or
        # shared text hash; imported and companion grants remain untouched.
        omit_owner_license = False
        if local_package and package.get("source") is None:
            relative = Path(os.path.relpath(Path(package["manifest_path"]).resolve(), ROOT.resolve())).as_posix()
            omit_owner_license = (FIRST_PARTY_MANIFESTS.get(relative) == (package["name"], ".")
                                  and package.get("license") == "MIT")
        # Package names/versions are metadata, not output paths supplied by an installer.
        label = hashlib.sha256(key.encode()).hexdigest()[:16]
        copied = []
        for number, source in enumerate(sorted(candidates)):
            regular(source)
            if omit_owner_license and source == ROOT.resolve() / "LICENSE":
                continue
            original = output / "share" / "dependency-notices" / label / f"{number:02d}-{source.name}"
            if content_addressed:
                expected = digest(source)
                destination = output / "share" / "dependency-notices" / "sha256" / expected
                if destination.exists():
                    regular(destination)
                    if digest(destination) != expected:
                        raise ValueError("Notice content identity changed")
                else:
                    copy(source, destination)
                if digest(destination) != expected:
                    raise ValueError("Notice content changed during collection")
                copied.append({"path": str(destination.relative_to(output)), "sha256": expected,
                               "original_path": str(original.relative_to(output)), "original_filename": source.name})
            else:
                copy(source, original)
                copied.append({"path": str(original.relative_to(output)), "sha256": digest(original)})
        index.append({"name": package["name"], "version": package["version"],
                      "license_expression": package.get("license"), "source": package.get("source"), "files": copied, **supplement_metadata})
    destination = output / "share" / "dependency-notices.json"
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(json.dumps(index, indent=2, sort_keys=True) + "\n")
    destination.chmod(0o644)


def package_project_notices(output: Path, *, local_package: bool = False) -> None:
    """Preserve attribution; private owner may waive only the first-party copy."""
    names = ("NOTICE", "THIRD_PARTY_LICENSES.md") if local_package else ("LICENSE", "NOTICE", "THIRD_PARTY_LICENSES.md")
    for name in names:
        copy(ROOT / name, output / "share" / name)


def require_legacy_desktop() -> None:
    raise ValueError("The historical desktop bundle has been retired. Use --component vpn-helper for the separate helper or desktop-native/README.md for active Qt.")


def build_bundle(output: Path, arch: str, jobs: int, archive: bool, component: str = "full") -> None:
    if component not in ("full", "vpn-helper"):
        raise ValueError("Unknown Linux package component")
    helper_only = component == "vpn-helper"
    if not helper_only:
        require_legacy_desktop()
    if platform.system() != "Linux":
        raise ValueError("This release packager requires an ordinary Linux build host")
    if output.exists() or output.is_symlink():
        raise ValueError("Choose a new output directory; existing deliverables are preserved")
    target = f"{arch}-unknown-linux-gnu"
    env = os.environ.copy()
    env["CARGO_BUILD_JOBS"] = str(jobs)
    # Each frontend has a separate feature graph; builds are sequential.
    graphs = (
        ["-p", "centeral", "--no-default-features", "--features", "desktop,linux-vpn", "--bin", "mysync"],
        ["-p", "centeral", "--no-default-features", "--features", "tui,linux-vpn", "--bin", "centeral-tui"],
        ["-p", "centeral-vpn", "--no-default-features", "--features", "linux-backend", "--bin", "centeral-vpn-helper"],
    )
    for arguments in graphs[-1:] if helper_only else graphs:
        cargo(["build", "--release", "--locked", "--target", target, "--jobs", str(jobs), *arguments], env)
    # Metadata uses the real locked package graph, including resolved/hickory and their sources.
    metadata_args = ["metadata", "--locked", "--format-version", "1", "--filter-platform", target, "--no-default-features"]
    if helper_only:
        metadata_args += ["--manifest-path", str(ROOT / "crates/centeral-vpn/Cargo.toml"), "--features", "linux-backend"]
    else:
        metadata_args += ["--features", "centeral/desktop,centeral/tui,centeral/linux-vpn,centeral-vpn/linux-backend"]
    metadata = json.loads(cargo(metadata_args, env, capture=True).stdout)
    binaries = Path(metadata["target_directory"]) / target / "release"
    output.mkdir(parents=True)
    marker = output / "INCOMPLETE"
    marker.write_text("Packaging has not completed. No installation should use this directory.\n")
    if not helper_only:
        copy(binaries / "mysync", output / "bin/mysync", 0o755, elf_target=target)
        copy(binaries / "centeral-tui", output / "bin/centeral-tui", 0o755, elf_target=target)
    copy(binaries / "centeral-vpn-helper", output / "libexec/centeral-vpn-helper", 0o755, elf_target=target)
    source = ROOT / "packaging/linux"
    for name in POLICIES:
        copy(source / name, output / "polkit" / name)
    for name in ("install-vpn-helper.py", "vpn-helper.example.json", "README.md"):
        copy(source / name, output / name)
    package_project_notices(output)
    if helper_only:
        package_dependency_notices(metadata, output, root_packages=("centeral-vpn",))
    else:
        spec = importlib.util.spec_from_file_location("centeral_distribution_notices", ROOT / "distribution_notices.py")
        if spec is None or spec.loader is None:
            raise ValueError("Desktop notice helper is unavailable")
        notices = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(notices)
        notices.copy_desktop_notices(output / "bin/mysync")
        package_dependency_notices(metadata, output, require_desktop_ui=True)
    files = {}
    for path in sorted(output.rglob("*")):
        if path.is_dir() or path == marker:
            continue
        files[str(path.relative_to(output))] = {"sha256": digest(path), "bytes": path.stat().st_size,
                                               "mode": stat.S_IMODE(path.stat().st_mode)}
    manifest = {"format": HELPER_FORMAT if helper_only else FORMAT, "target": target, "profile": "release", "cargo_lock_sha256": digest(ROOT / "Cargo.lock"),
                "vpn_helper_capabilities": ["device_name_aliases_v1"],
                "files": files, "vpn_helper": {source: {"destination": dest, "mode": mode}
                    for source, (dest, mode) in INSTALL_PATHS.items()}}
    if helper_only:
        manifest.update(component="vpn-helper", build_features=["linux-backend"], notice_roots=["centeral-vpn"])
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    marker.unlink()
    if archive:
        archive_path = output.with_name(output.name + ".tar.gz")
        with tarfile.open(archive_path, "x:gz") as packed:
            for path in sorted(output.rglob("*")):
                if path.is_symlink():
                    raise ValueError("Release payload unexpectedly contains a symlink")
                packed.add(path, arcname=f"{output.name}/{path.relative_to(output)}", recursive=False)
    print(f"{'VPN helper component' if helper_only else 'Release bundle'}: {output}")
    print("Nothing was installed; normal administrator setup is a separate explicit step.")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--arch", choices=("x86_64", "aarch64"), default="aarch64" if platform.machine().lower() in {"aarch64", "arm64"} else "x86_64")
    parser.add_argument("--jobs", type=int, default=1)
    parser.add_argument("--archive", action="store_true")
    parser.add_argument("--component", choices=("full", "vpn-helper"), default="full",
                        help="Historical Iced full bundle (currently unavailable), or the separate complete VPN helper component")
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    build_bundle(args.output.absolute(), args.arch, args.jobs, args.archive, args.component)


if __name__ == "__main__":
    main()
