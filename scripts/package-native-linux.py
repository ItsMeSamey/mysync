#!/usr/bin/env python3
"""Assemble an explicitly qualified *prebuilt* native desktop for Pacman.

No Cargo, compiler, network, service command, application execution or install.
Run with the same private RO source/vendor mounts used for the actual Cargo
metadata receipt so license attribution is to the actual resolved package.
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import struct
import subprocess
import tarfile
import tomllib
from urllib.parse import unquote

POLICY_ROOT = Path(__file__).resolve().parents[1]
ROOT = POLICY_ROOT
FORMAT = "centeral.native-desktop-prebuilt.v2"
RETAINED_FORMAT = "centeral.native-desktop-prebuilt.v3"
PRODUCTION_FORMAT = "centeral.native-desktop-prebuilt.v4"
ACCOUNT_UI_FORMAT = "centeral.native-desktop-prebuilt.v5"
CLIENT_HELPERS_FORMAT = "centeral.native-desktop-prebuilt.v6"
UNIFIED_FORMAT = "centeral.native-desktop-prebuilt.v9"
PROVIDER_CAPABILITY = "mysync-ore1-resource=1"
PRODUCTION_FORMATS = (PRODUCTION_FORMAT, ACCOUNT_UI_FORMAT, CLIENT_HELPERS_FORMAT)
RETAINED_FORMATS = (RETAINED_FORMAT, *PRODUCTION_FORMATS)
PACKAGE = "smallthingz.centeral"
TARGET = "x86_64-unknown-linux-gnu"
FEATURES = {"desktop-provider-owner", "local-account", "mesh-core"}
UNIFIED_FEATURES = FEATURES | {"desktop-owned-data", "lan-discovery"}
# Selected desktop-only specialized source features. Keyboard mode4 is part
# of desktop-owned-data; typed-keyboard-broker is Android-only and forbidden.
SPECIALIZED_SOURCE_FEATURES = {"desktop-native-control", "desktop-native-folder",
                               "desktop-native-control-file", "desktop-native-mail", "reviewed-read-wake"}
MODE_POLICY = {
    "keyboard": {"feature": "desktop-owned-data", "provider": "mysync-ore1-keyboard=1", "client": "mysync-client-keyboard=1",
                 "exports": {"keyboard_offer"}, "checks": {"actual_keyboard_principal", "actual_typed_offer", "original_owner_refusal"}},
    "control-portable": {"feature": "desktop-native-control", "provider": "mysync-ore1-control-portable=1", "client": "mysync-client-control-portable=1",
                         "exports": {"control_portable_open", "control_portable_read", "control_portable_write", "control_portable_close", "control_portable_free"},
                         "checks": {"actual_control_principal", "actual_retained_roster_chunk", "absent_empty_distinct", "foreign_writer_refusal", "cancel_without_replay", "provider_generation_refusal", "actual_peer_replication"}},
    "control-head-watch": {"feature": "desktop-native-control", "provider": "mysync-ore1-control-head-watch=1", "client": "mysync-client-control-head-watch=1",
                        "exports": {"control_portable_wait_heads"}, "requires_modes": {"control-portable"},
                        "checks": {"actual_control_head_initial_snapshot", "actual_durable_remote_head", "actual_head_coalescing", "actual_nonhead_and_replay_no_pulse", "actual_head_wait_cancel_retirement", "actual_head_owner_retirement"}},
    "folder": {"feature": "desktop-native-folder", "provider": "mysync-ore1-folder=1", "client": "mysync-client-folder=1",
               "exports": {"folder_browse_ack", "folder_browse_catalog_next", "folder_browse_close", "folder_browse_free", "folder_browse_open", "folder_browse_refresh", "folder_browse_request", "folder_browse_select", "folder_frame_free", "folder_frame_header", "folder_frame_raw", "folder_host_free", "folder_host_next", "folder_host_open", "folder_host_reply", "folder_request"},
               "checks": {"actual_folder_mode8", "actual_folder_mode9", "actual_folder_mode10", "original_owner_refusal", "cancel_without_replay", "actual_folder_roundtrip"}},
    "control-file": {"feature": "desktop-native-control-file", "provider": "mysync-ore1-control-file=1", "client": "mysync-client-control-file=1",
                     "exports": {"control_file_roster", "control_file_roster_len", "control_file_roster_owner", "control_file_roster_device", "control_file_roster_free", "control_file_review", "control_file_status", "control_file_start", "control_file_cancel"},
                     "checks": {"actual_control_file_principal", "original_unlinked_fd", "actual_encrypted_peer_save", "duplicate_offer_before_after_durable_refused", "other_process_status_allowed_cancel_refused", "actual_original_cancel_durable", "provider_generation_refusal", "same_original_durable_successor"}},
    "control-file-status-v2": {"feature": "desktop-native-control-file", "provider": "mysync-ore1-control-file-status-v2=1", "client": "mysync-client-control-file-status-v2=1",
                     "exports": {"control_file_status_v2"}, "requires_modes":{"control-file"},
                     "checks": {"actual_debt_lane_isolation", "actual_exact_old_local_retirement", "original_unresolved_never_remote_completion", "durable_worker_nonadmission", "fresh_sender_durable_ack"}},
    "folder-wake": {"feature": "reviewed-read-wake", "provider": "mysync-ore1-folder-wake=1", "client": "mysync-client-folder-wake=1",
                    "exports": {"folder_browse_open_v2", "folder_browse_wake"}, "requires_modes": {"folder"},
                    "checks": {"actual_folder_v2_principal", "actual_previous_provider_retired", "actual_reviewed_wake_route", "actual_original_same_owner_read", "cancel_without_replay", "provider_generation_refusal"}},
    "mail-owned": {"feature": "desktop-native-mail", "provider": "mysync-ore1-mail-owned=1", "client": "mysync-client-mail-owned=1",
                   "exports": {"mail_register_app", "mail_register_resource", "mail_get", "mail_put", "mail_seed_credentials", "mail_seal", "mail_open", "mail_devices", "mail_session", "mail_session_peer"},
                   "checks": {"actual_mail_principal", "ordinary_fixed_resource_roundtrip", "only_current_writer", "foreign_writer_refusal", "atomic_seed_all_historical_absent", "conditional_seed_existing_no_overwrite", "actual_consumer_mode11"}},
}
CANONICAL_ROUTE_CHECKS = {"wikidict": {"actual_canonical_principal", "actual_own_resource_roundtrip", "foreign_scope_refusal"}}
COMMON_RUNTIME_CHECKS = {"actual_kernel_peer_identity", "actual_ordinary_resource", "actual_roster", "cancel_without_replay", "provider_generation_refusal"}
VAULT_EXPORTS = {"vault_identity", "vault_exchange"}
VAULT_RUNTIME_CHECKS = {"actual_vault_mode0_roundtrip", "actual_vault_fields1_bidirectional",
                        "actual_vault_read_only_cancel", "actual_vault_wrong_account_fd_drop",
                        "actual_vault_generation_refusal", "actual_vault_peer_opaque_parity"}

def vault_qualified(proof):
    if not isinstance(proof,dict) or proof.get("format")!="mysync.native-provider-api-proof.v2":
        return False
    exports=proof.get("client_exports")
    evidence=proof.get("vault_checks")
    return (isinstance(exports,list) and all(isinstance(e,str) for e in exports)
            and VAULT_EXPORTS <= set(exports) and isinstance(evidence,dict)
            and set(evidence)==VAULT_RUNTIME_CHECKS and all(v is True for v in evidence.values()))


def unified_features(value=None):
    if value is None:
        return set(UNIFIED_FEATURES)
    require(isinstance(value,list) and all(isinstance(f,str) for f in value)
            and value==sorted(set(value)), "Invalid selected desktop feature list")
    features=set(value)
    require(UNIFIED_FEATURES <= features <= UNIFIED_FEATURES | SPECIALIZED_SOURCE_FEATURES,
            "Unknown or incomplete selected desktop provider features")
    return features

def qualified_modes(proof):
    return set(proof.get("modes", {})) if proof is not None else set()

def provider_capabilities(proof=None):
    return [PROVIDER_CAPABILITY,*[MODE_POLICY[m]["provider"] for m in sorted(qualified_modes(proof))]]

def client_capabilities(proof):
    caps = ["libmysync.so=1-64", "mysync-client-abi=1", *[MODE_POLICY[m]["client"] for m in sorted(qualified_modes(proof))]]
    if vault_qualified(proof):
        caps.append("mysync-client-vault=1")
    return caps
# Provider and ui-host are owned by smallthingz.central-runtime. The
# account package owns the folder helper used by system file managers.
BINARIES = ("centeral-folders", "mysync", "centeral-account", "centeral-passwords")
CLIENT_HELPER_BINARIES = (*BINARIES, "centeral-control-sync")
RUNTIME_DEPS = ["glibc", "libgcc", "libstdc++", "qt6-base>=6.12.1", "qt6-svg>=6.12.1",
                "bash", "coreutils", "systemd", "smallthingz.central-runtime>=0.1.0-2"]
PRODUCTION_RUNTIME_DEPS = [*RUNTIME_DEPS[:-1], "smallthingz.central-runtime>=0.1.0-5"]
# Exact selected public CentralPanel Apache and derived MIT grants.
# If the selected source closure later changes, review additional notices rather
# than silently substituting unrelated grants from the public UI checkout.
UI_GRANTS = {
    "LICENSE.txt": "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
    "qt/include/smallthingz/LICENSE-myted": "8374cc34466259a127b88bc1dc568718967744a4f060caaec6e3bb9ce6368862",
    "qt/licenses/MyVid-MIT.txt": "8374cc34466259a127b88bc1dc568718967744a4f060caaec6e3bb9ce6368862",
}
FORBIDDEN_PREFIXES = ("iced", "wgpu", "winit", "cryoglyph", "ratatui", "crossterm",
                      "centeral-vpn", "centeralssh", "centeralsync", "smallthingz-centeral-stop-review",
                      "native-ui-iced", "native-ui-panel-layout")
HEX = re.compile(r"[0-9a-f]{64}\Z")
GIT_ID = re.compile(r"[0-9a-f]{40}\Z")
SOURCE = POLICY_ROOT / "packaging/linux"


def require(ok: bool, message: str) -> None:
    if not ok:
        raise ValueError(message)


def exact_keys(value: dict, keys: set[str], label: str) -> None:
    require(isinstance(value, dict) and set(value) == keys, f"Unexpected {label} fields")


def physical(path: Path) -> Path:
    require(path.is_absolute() and path == path.resolve(strict=True), "Non-physical input path")
    require(stat.S_ISREG(path.lstat().st_mode), "Expected regular input")
    return path


def directory(path: Path) -> Path:
    require(path.is_absolute() and path == path.resolve(strict=True), "Non-physical directory")
    require(stat.S_ISDIR(path.lstat().st_mode), "Expected directory")
    return path


def sha(path: Path) -> str:
    with physical(path).open("rb") as stream:
        value = hashlib.file_digest(stream, "sha256")
    return value.hexdigest()


def check(path: Path, expected: str) -> Path:
    require(isinstance(expected, str) and HEX.fullmatch(expected) is not None, "Invalid SHA-256 pin")
    require(sha(path) == expected, "Input digest changed")
    return path


def relative_pin(root: Path, relative: str) -> Path:
    p = PurePosixPath(relative)
    require(not p.is_absolute() and p.parts and all(x not in (".", "..") for x in p.parts)
            and str(p) == relative and "\\" not in relative, "Unsafe relative input name")
    result = physical(root / relative)
    require(result.is_relative_to(root), "Input escapes authorized root")
    return result


UI_SELECTED_PATHS = {
    "LICENSE.txt",
    "qt/applications/central/CMakeLists.txt",
    "qt/applications/central/README.md",
    "qt/applications/central/include/smallthingz/central/panel.hpp",
    "qt/applications/central/include/smallthingz/central/account.hpp",
    "qt/applications/central/include/smallthingz/central/personal_apps.hpp",
    "qt/include/smallthingz/chrome.hpp",
    "qt/include/smallthingz/properties.hpp",
    "qt/properties.cpp",
    "qt/applications/central/panel_tests.cpp",
    "qt/include/smallthingz/sharp_style.hpp",
    "qt/include/smallthingz/surface_palette.hpp",
    "qt/include/smallthingz/tooltip.hpp",
    "qt/include/smallthingz/scroll_style.hpp",
    "qt/include/smallthingz/surface_color.hpp",
    "qt/include/smallthingz/widgets.hpp",
    "qt/surfaces.cpp",
    "qt/controls.cpp",
    "qt/include/smallthingz/desktop_ui.hpp",
    "qt/include/smallthingz/desktop_theme.hpp",
    "qt/include/smallthingz/system_palette.hpp",
    "qt/include/smallthingz/icon_theme.hpp",
    "qt/licenses/MyVid-MIT.txt",
    "qt/include/smallthingz/LICENSE-myted",
}
UI_PIN_FIELDS = {"commit", "tree", "archive_sha256", "component", "license_root", "license_derived", "license_theme"}


def verify_ui_selection(pin_file: Path, ui_root: Path, ui: dict) -> None:
    # The upstream archive digest is checked before extraction by the reviewed
    # build admission. Here independently recheck the exact pinned source
    # identity and every compiler/notice input, not just a regex-valid receipt.
    pin = {}
    for row in physical(pin_file).read_text().splitlines():
        k, sep, value = row.partition("=")
        require(sep == "=" and bool(k) and k not in pin and bool(value), "Invalid shared UI pin row")
        pin[k] = value
    require(set(pin) == UI_PIN_FIELDS | {"file." + p for p in UI_SELECTED_PATHS},
            "Unexpected shared UI pin fields")
    require(GIT_ID.fullmatch(pin["commit"]) is not None and GIT_ID.fullmatch(pin["tree"]) is not None
            and HEX.fullmatch(pin["archive_sha256"]) is not None
            and pin["component"] == "qt/applications/central"
            and pin["license_root"] == "LICENSE.txt"
            and pin["license_derived"] == "qt/include/smallthingz/LICENSE-myted"
            and pin["license_theme"] == "qt/licenses/MyVid-MIT.txt",
            "Invalid shared UI source pin")
    require((ui["commit"], ui["tree"]) == (pin["commit"], pin["tree"]),
            "Qualified receipt differs from pinned shared UI commit/tree")
    for relative in sorted(UI_SELECTED_PATHS):
        check(relative_pin(ui_root, relative), pin["file." + relative])


def load_collector():
    spec = importlib.util.spec_from_file_location("centeral_linux_notices", POLICY_ROOT / "scripts/package-linux.py")
    require(spec is not None and spec.loader is not None, "Missing canonical notice collector")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module.ROOT = ROOT
    return module


def selected_graph(metadata: dict, vendor: Path, collector) -> tuple[list[dict], str]:
    require(Path(metadata["workspace_root"]) == ROOT, "Metadata must name this private source root")
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    require(len(packages) == len(metadata["packages"]) and len(nodes) == len(metadata["resolve"]["nodes"]),
            "Duplicate graph identity")
    root = metadata["resolve"]["root"]
    require(packages[root]["name"] == "centeral" and Path(packages[root]["manifest_path"]) == ROOT / "Cargo.toml"
            and packages[root]["source"] is None and set(nodes[root]["features"]) == FEATURES,
            "Wrong native desktop Provider feature graph")
    selected = set()
    todo = [root]
    while todo:
        key = todo.pop()
        if key in selected:
            continue
        package, node = packages[key], nodes[key]
        selected.add(key)
        name = package["name"]
        require(not name.startswith(FORBIDDEN_PREFIXES), "Legacy frontend, VPN or other app dependency selected")
        require("owned-relay-fixture" not in node["features"],
                "Dev-only owned relay fixture must not enter the production metadata graph")
        manifest = physical(Path(package["manifest_path"]))
        source = package["source"]
        if source is None:
            require(manifest.is_relative_to(ROOT), "Unexpected local source outside projection")
        else:
            require(source == "registry+https://github.com/rust-lang/crates.io-index"
                    and manifest.is_relative_to(vendor), "Unexpected dependency source outside public vendor")
        for dep in node["deps"]:
            target = packages[dep["pkg"]]
            if collector.dependency_enabled(package, node, dep, target):
                todo.append(dep["pkg"])
    rows = sorted(({"id": k, "name": packages[k]["name"], "version": packages[k]["version"],
                    "source": packages[k]["source"], "features": sorted(nodes[k]["features"])}
                   for k in selected), key=lambda row: row["id"])
    fingerprint = hashlib.sha256((json.dumps(rows, sort_keys=True, separators=(",", ":")) + "\n").encode()).hexdigest()
    return [packages[k] for k in sorted(selected)], fingerprint


# Cargo metadata resolves all workspace members and dev features together; the
# normal selected desktop build does not. Bind its exact normal/build tree to
# the actual complete Cargo compiler-artifact stream, rather than editing the
# metadata or admitting the Android/dev feature union as a product graph.
TREE_LINE = re.compile(r"([A-Za-z0-9_-]+) v([0-9A-Za-z.+-]+)(?: \((/[^()]+)\))?"
                       r"(?: \(proc-macro\))?\|([A-Za-z0-9_,+./-]*)(?: \(\*\))?\Z")


def production_graph(metadata: dict, vendor: Path, tree: str, artifacts: str,
                     product_bins: frozenset[str] = frozenset({"centeral-provider", "centeral-folders"}),
                     root_features: set[str] = FEATURES) -> tuple[list[dict], str, dict]:
    require(Path(metadata["workspace_root"]) == ROOT, "Metadata must name this private source root")
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    require(len(packages) == len(metadata["packages"]) and len(nodes) == len(metadata["resolve"]["nodes"]),
            "Duplicate graph identity")
    root = metadata["resolve"]["root"]
    require(packages[root]["name"] == "centeral" and Path(packages[root]["manifest_path"]) == ROOT / "Cargo.toml"
            and packages[root]["source"] is None, "Wrong native desktop Provider root")
    require(root in nodes, "Selected root absent from metadata resolution")
    return verify_artifact_tree({key: p for key,p in packages.items() if key in nodes},
                                root, vendor, tree, artifacts, product_bins, root_features)


def manifest_value(package: dict, manifest: Path, key: str, default=None):
    value = package.get(key, default)
    if not (isinstance(value, dict) and value.get("workspace") is True):
        return value
    candidates = []
    if package.get("workspace"):
        candidates.append((manifest.parent / package["workspace"]).resolve() / "Cargo.toml")
    candidates.extend(parent / "Cargo.toml" for parent in manifest.parents)
    for candidate in candidates:
        if candidate.is_file() and candidate.is_relative_to(ROOT):
            values = tomllib.loads(candidate.read_text()).get("workspace", {}).get("package", {})
            if key in values:
                return values[key]
    raise ValueError(f"Missing workspace package declaration: {manifest.name}:{key}")


def manifest_features(document: dict) -> set[str]:
    features = set(document.get("features", {}))
    # Cargo can synthesize optional-dependency features. Actual tree and
    # compiler-artifact variants must still agree, so don't infer selection.
    sections = [document, *document.get("target", {}).values()]
    for section in sections:
        for key in ("dependencies", "build-dependencies", "dev-dependencies"):
            for name, dep in section.get(key, {}).items():
                if isinstance(dep, dict) and dep.get("optional") is True:
                    features.add(name)
    return features


def selected_product_graph(metadata: dict, vendor: Path, tree: str, artifacts: str, root_features=None):
    """Normal MySync graph directly from actual artifacts, lock and manifests.

    Cargo metadata without dependencies identifies this workspace/target; full
    workspace metadata would need to download unused Android/legacy packages.
    The actual selected tree and compiler artifact stream remain authoritative.
    """
    require(Path(metadata["workspace_root"]) == ROOT, "Metadata must name this private source root")
    roots = [p for p in metadata["packages"] if p["manifest_path"] == str(ROOT / "Cargo.toml")]
    require(len(roots) == 1 and roots[0]["name"] == "centeral" and roots[0]["source"] is None,
            "Wrong native desktop Provider root")
    root = roots[0]["id"]
    targets = [t for t in roots[0]["targets"] if t["name"] == "mysync" and t["kind"] == ["bin"]]
    require(len(targets) == 1 and targets[0]["required-features"] == ["desktop-owned-data"]
            and targets[0]["src_path"] == str(ROOT / "src/bin/mysync.rs"), "Wrong product target")
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
    locked = {(p["name"], p["version"], p.get("source")) for p in lock["package"]}
    packages = {}
    for line in artifacts.splitlines():
        row = json.loads(line)
        if row.get("reason") != "compiler-artifact":
            continue
        ident = row["package_id"]
        if ident in packages:
            require(row["manifest_path"] == packages[ident]["manifest_path"], "Artifact manifest changed")
            continue
        manifest = physical(Path(row["manifest_path"]))
        kind, separator, suffix = ident.partition("#")
        require(bool(separator), "Malformed Cargo package identity")
        source = kind if kind.startswith("registry+") else None
        require((source == "registry+https://github.com/rust-lang/crates.io-index"
                 and manifest.is_relative_to(vendor)) or (source is None and kind.startswith("path+file://")
                 and Path(unquote(kind.removeprefix("path+file://"))) == manifest.parent
                 and manifest.is_relative_to(ROOT)), "Unexpected selected package path/source")
        document = tomllib.loads(manifest.read_text())
        package = document["package"]
        name = package["name"]
        version = manifest_value(package, manifest, "version")
        require(isinstance(name, str) and isinstance(version, str) and (name, version, source) in locked
                and suffix in (version, name + "@" + version), "Selected manifest differs from locked Cargo identity")
        packages[ident] = {"id": ident, "name": name, "version": version, "source": source,
            "manifest_path": str(manifest), "features": manifest_features(document),
            "license": manifest_value(package, manifest, "license"),
            "license_file": manifest_value(package, manifest, "license-file"),
            "repository": manifest_value(package, manifest, "repository"),
            "authors": manifest_value(package, manifest, "authors", [])}
    require(root in packages, "Actual artifact stream lacks product root")
    return verify_artifact_tree(packages, root, vendor, tree, artifacts, frozenset({"mysync"}), UNIFIED_FEATURES if root_features is None else root_features)


def verify_artifact_tree(packages: dict, root: str, vendor: Path, tree: str, artifacts: str,
                         product_bins: frozenset[str], root_features: set[str]) -> tuple[list[dict], str, dict]:
    by_name = {}
    for p in packages.values():
        by_name.setdefault((p["name"], p["version"]), []).append(p)

    def variant(p, features):
        require(isinstance(features, list) and all(isinstance(f, str) for f in features)
                and len(features) == len(set(features)) and set(features) <= set(p["features"]),
                "Invalid selected feature variant")
        name = p["name"]
        require(not name.startswith(FORBIDDEN_PREFIXES), "Legacy frontend, VPN or other app dependency selected")
        require("owned-relay-fixture" not in features and "typed-keyboard-broker" not in features,
                "Dev-only or Android-only feature selected")
        manifest = physical(Path(p["manifest_path"]))
        if p["source"] is None:
            require(manifest.is_relative_to(ROOT), "Unexpected local source outside projection")
        else:
            require(p["source"] == "registry+https://github.com/rust-lang/crates.io-index"
                    and manifest.is_relative_to(vendor), "Unexpected dependency source outside public vendor")
        return p["id"], tuple(sorted(features))

    selected = set()
    root_variant = (root, tuple(sorted(root_features)))
    require(bool(tree) and tree.endswith("\n"), "Incomplete production tree")
    for line in tree.splitlines():
        match = TREE_LINE.fullmatch(line)
        require(match is not None, "Invalid production tree line")
        name, version, path, feature_text = match.groups()
        candidates = [p for p in by_name.get((name, version), [])
                      if ((path is None and p["source"] is not None) or
                          (path is not None and p["source"] is None and
                           Path(p["manifest_path"]).parent == Path(path)))]
        require(len(candidates) == 1, "Production tree identity is absent or ambiguous")
        row = variant(candidates[0], feature_text.split(",") if feature_text else [])
        require(bool(selected) or row == root_variant, "Wrong native desktop Provider root features")
        selected.add(row)
    require({v for v in selected if v[0] == root} == {root_variant}, "Wrong native desktop Provider root features")

    actual = set()
    binaries = {}
    require(bool(artifacts) and artifacts.endswith("\n"), "Incomplete Cargo artifact stream")
    finished = False
    for line in artifacts.splitlines():
        require(not finished, "Records after Cargo build finished")
        row = json.loads(line)
        reason = row["reason"]
        if reason == "build-finished":
            require(row.get("success") is True, "Cargo build did not finish successfully")
            finished = True
            continue
        if reason in ("compiler-message", "build-script-executed"):
            continue
        require(reason == "compiler-artifact", "Unknown Cargo artifact record")
        p = packages.get(row["package_id"])
        require(p is not None and row["manifest_path"] == p["manifest_path"], "Artifact identity absent or differs from metadata")
        actual.add(variant(p, row["features"]))
        target = row["target"]
        kinds = target["kind"]
        require(kinds in (["lib"], ["rlib"], ["proc-macro"], ["custom-build"], ["bin"]), "Unexpected product artifact kind")
        require(row["profile"]["test"] is False, "Test artifact selected")
        if kinds == ["bin"]:
            name = target["name"]
            require(p["id"] == root and name in product_bins and name not in binaries,
                    "Unexpected or duplicate product executable")
            binaries[name] = row
    require(finished and actual == selected, "Cargo tree and actual artifact feature variants differ")
    require(set(binaries) == product_bins, "Actual product executable set differs")
    rows = [{"id": key, "name": packages[key]["name"], "version": packages[key]["version"],
             "source": packages[key]["source"], "features": list(features)}
            for key, features in sorted(selected)]
    fingerprint = hashlib.sha256((json.dumps(rows, sort_keys=True, separators=(",", ":")) + "\n").encode()).hexdigest()
    return [packages[key] for key in sorted({key for key, _ in selected})], fingerprint, binaries


def client_package_format(receipt: dict) -> bool:
    return receipt.get("format") in (ACCOUNT_UI_FORMAT, CLIENT_HELPERS_FORMAT)


def package_binaries(receipt: dict) -> tuple[str, ...]:
    return CLIENT_HELPER_BINARIES if receipt.get("format") == CLIENT_HELPERS_FORMAT else BINARIES


def product_release_binaries(receipt: dict) -> frozenset[str]:
    if receipt.get("format") == CLIENT_HELPERS_FORMAT:
        return frozenset({"centeral-account", "centeral-control-sync"})
    if receipt.get("format") == ACCOUNT_UI_FORMAT:
        return frozenset({"centeral-account"})
    return frozenset({"centeral-provider", "centeral-folders"})


def compiled_package_binaries(receipt: dict) -> set[str]:
    if receipt.get("format") == CLIENT_HELPERS_FORMAT:
        return {"centeral-account", "centeral-control-sync"}
    if receipt.get("format") == ACCOUNT_UI_FORMAT:
        return {"centeral-account", "mysync"}
    return {"centeral-folders"}


def verify_release_binaries(binaries: dict, receipt: dict) -> None:
    account_ui = client_package_format(receipt)
    expected = product_release_binaries(receipt)
    exact_keys(binaries, expected, "actual product executable set")
    if not account_ui:
        exact_keys(receipt["release_provider"], {"sha256", "bytes"}, "release provider identity")
    for name, row in binaries.items():
        profile = row["profile"]
        require(profile["opt_level"] == "3" and profile["debug_assertions"] is False and profile["test"] is False,
                "Product executable is not normal optimized release")
        executable = physical(Path(row["executable"]))
        require(executable.name == name and executable.parent.name == "release" and
                executable.parent.parent.name == TARGET and str(executable) in row["filenames"], "Unexpected product executable path")
        pin = receipt["release_provider"] if name == "centeral-provider" else receipt["binaries"][name]
        require(type(pin["bytes"]) is int and pin["bytes"] > 64 and executable.stat().st_size == pin["bytes"], "Wrong release executable size")
        check(executable, pin["sha256"])


def safe_copy(collector, source: Path, destination: Path, expected: str,
              mode: int = 0o644, elf: bool = False) -> None:
    check(source, expected)
    collector.copy(source, destination, mode, elf_target=TARGET if elf else None)
    check(destination, expected)


SERVICE_PAYLOAD = (
    ("packaging/centeral-provider.service", "usr/lib/systemd/user/centeral-provider.service", "unit_sha256", 0o644),
    ("packaging/linux/centeral-wake.service", "usr/lib/systemd/user/centeral-wake.service", "wake_unit_sha256", 0o644),
    ("packaging/linux/centeral-wake", "usr/lib/centeral/wake", "wake_script_sha256", 0o755),
)


def stage_service_payload(collector, payload: Path, receipt: dict) -> None:
    # Both units and the watch consumer ship inert. Resume requires both units.
    for source, destination, pin, mode in SERVICE_PAYLOAD:
        safe_copy(collector, ROOT / source, payload / destination, receipt[pin], mode)


def relocate_notices(notices: Path, licenses: Path, *, content_addressed: bool = False) -> None:
    # Preserve the collector's documented relative path prefix verbatim. The
    # existing JSON records share/dependency-notices/... relative to its output
    # root, not relative to share itself.
    root = directory(notices)
    index = json.loads(physical(root / "share/dependency-notices.json").read_text())
    require(isinstance(index, list) and index, "Missing dependency notice index")
    indexed = {}
    original_paths = set()
    for record in index:
        require(isinstance(record.get("files"), list) and record["files"], "Missing package notice files")
        for row in record["files"]:
            rel = row["path"]
            if content_addressed:
                exact_keys(row, {"path", "sha256", "original_path", "original_filename"}, "deduplicated notice")
                original = row["original_path"]
                name = row["original_filename"]
                require(isinstance(original, str) and isinstance(name, str) and bool(name)
                        and Path(name).name == name and "\\" not in name
                        and re.fullmatch(r"share/dependency-notices/[0-9a-f]{16}/[0-9]{2,}-" + re.escape(name), original) is not None
                        and original not in original_paths, "Invalid or duplicate original notice attribution")
                original_paths.add(original)
                require(rel == "share/dependency-notices/sha256/" + row["sha256"]
                        and (rel not in indexed or indexed[rel] == row["sha256"]),
                        "Conflicting content-addressed notice identity")
            else:
                require(rel.startswith("share/dependency-notices/") and rel not in indexed,
                        "Duplicate or out-of-root dependency notice")
            check(relative_pin(root, rel), row["sha256"])
            indexed[rel] = row["sha256"]
    actual = {p.relative_to(root).as_posix() for p in (root / "share/dependency-notices").rglob("*")
              if not stat.S_ISDIR(p.lstat().st_mode)}
    require(actual == set(indexed), "Unindexed dependency notice member")
    licenses.parent.mkdir(parents=True)
    require(not licenses.exists() and not licenses.is_symlink(), "Notice destination already exists")
    root.rename(licenses)
    for rel, digest in indexed.items():
        check(relative_pin(licenses, rel), digest)


def make_payload_archive(payload: Path, archive: Path, *, skip_paths=frozenset(), canonical_modes=False) -> None:
    # Exact regular files/directories only; canonical owner/mode/mtime, no path
    # disclosure, hardlinks, absolute entries or execution of input programs.
    with archive.open("xb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as zipped:
        with tarfile.open(mode="w|", fileobj=zipped, format=tarfile.USTAR_FORMAT) as packed:
            for path in [payload, *sorted(payload.rglob("*"))]:
                if path != payload and path.relative_to(payload).as_posix() in skip_paths:
                    continue
                mode = path.lstat().st_mode
                require(stat.S_ISDIR(mode) or stat.S_ISREG(mode), "Non-file payload member")
                name = "payload" if path == payload else "payload/" + path.relative_to(payload).as_posix()
                item = tarfile.TarInfo(name)
                item.mode = (0o755 if stat.S_ISDIR(mode) else 0o644) if canonical_modes else stat.S_IMODE(mode)
                item.uid = item.gid = item.mtime = 0
                if stat.S_ISDIR(mode):
                    item.type = tarfile.DIRTYPE
                    packed.addfile(item)
                else:
                    item.size = path.stat().st_size
                    with path.open("rb") as stream:
                        packed.addfile(item, stream)


def retained_package_rows(metadata: Path, pin: dict, account_ui: bool = False) -> dict:
    keys = {"name", "version", "mtree_sha256", "desc_sha256"}
    if account_ui:
        keys.add("manifest_sha256")
    exact_keys(pin, keys, "retained package")
    require(pin["name"] == PACKAGE and isinstance(pin["version"], str)
            and re.fullmatch(r"[0-9A-Za-z.+_:-]+", pin["version"]) is not None,
            "Invalid retained installed package identity")
    root = directory(metadata)
    desc = check(root / "desc", pin["desc_sha256"]).read_text().splitlines()
    for field, expected in (("%NAME%", pin["name"]), ("%VERSION%", pin["version"])):
        require(desc.count(field) == 1 and desc.index(field) + 1 < len(desc)
                and desc[desc.index(field) + 1] == expected, "Retained package metadata identity changed")
    mtree = check(root / "mtree", pin["mtree_sha256"])
    rows = {}
    with gzip.open(mtree, "rt", encoding="utf-8") as stream:
        for line in stream:
            parts = line.split()
            if not parts or not parts[0].startswith("./usr/bin/"):
                continue
            name = parts[0].removeprefix("./usr/bin/")
            if name not in CLIENT_HELPER_BINARIES:
                continue
            fields = dict(x.split("=", 1) for x in parts[1:] if "=" in x)
            require(name not in rows and HEX.fullmatch(fields.get("sha256digest", "")) is not None
                    and fields.get("size", "").isdecimal(), "Invalid retained binary MTREE entry")
            rows[name] = {"sha256": fields["sha256digest"], "bytes": int(fields["size"])}
    return rows


def binary_identities(receipt: dict, metadata: Path | None) -> None:
    exact_keys(receipt["binaries"], set(package_binaries(receipt)), "binary set")
    retained = receipt["format"] in RETAINED_FORMATS
    require(retained == (metadata is not None), "Retained installed metadata must match receipt format")
    account_ui = client_package_format(receipt)
    old = retained_package_rows(metadata, receipt["retained_package"], account_ui) if retained else {}
    compiled = compiled_package_binaries(receipt)
    for name, row in receipt["binaries"].items():
        exact_keys(row, {"sha256", "bytes", "provenance"} if retained else {"sha256", "bytes"},
                   "binary identity")
        require(isinstance(row["sha256"], str) and HEX.fullmatch(row["sha256"]) is not None
                and type(row["bytes"]) is int and row["bytes"] > 64, "Invalid binary identity")
        if not retained:
            continue
        provenance = row["provenance"]
        if name in compiled:
            exact_keys(provenance, {"kind", "source_commit", "source_tree"}, "compiled binary provenance")
            require(provenance == {"kind": "compiled", "source_commit": receipt["source_commit"],
                                   "source_tree": receipt["source_tree"]}, "New compiled binary source mismatch")
        else:
            exact_keys(provenance, {"kind", "source_commit", "package", "version"}, "retained binary provenance")
            pin = receipt["retained_package"]
            require(provenance == {"kind": "retained_installed", "source_commit": None,
                                   "package": pin["name"], "version": pin["version"]},
                    "Retained binary source must not be attributed to new commit")
            require(old.get(name) == {"sha256": row["sha256"], "bytes": row["bytes"]},
                    "Retained binary differs from exact installed package MTREE")


def retained_notice_proof(metadata: Path, receipt: dict) -> tuple[list[dict], dict]:
    """Retain exact prior Rust dependency grants for unchanged installed binaries.

    An old package's payload manifest is not trusted by itself: its exact bytes
    and every referenced notice identity are anchored to the installed MTREE.
    Reuse is permitted only with the same lock and a byte-equivalent semantic
    notice closure. No old artifact is attributed to the new source commit.
    """
    pin = receipt["retained_package"]
    root = directory(metadata)
    manifest_file = check(root / "payload-manifest.json", pin["manifest_sha256"])
    old = json.loads(manifest_file.read_text())
    require(old.get("format") in ("centeral.native-desktop-payload.v4", "centeral.native-desktop-payload.v5",
                                   "centeral.native-desktop-payload.v6")
            and old.get("package") == PACKAGE and old.get("target") == TARGET
            and "0.1.0-" + str(old.get("pkgrel")) == pin["version"]
            and old.get("cargo_lock_sha256") == receipt["cargo_lock_sha256"],
            "Retained payload or Cargo lock differs")
    prefix = f"usr/share/licenses/{PACKAGE}/"
    manifest_path = prefix + "payload-manifest.json"
    paths = {manifest_path: {"sha256": sha(manifest_file), "bytes": manifest_file.stat().st_size}}
    old_files = old.get("files")
    require(isinstance(old_files, dict), "Missing retained payload file identities")
    index_path = prefix + "share/dependency-notices.json"
    index = physical(root / "dependency-notices.json")
    paths[index_path] = {"sha256": sha(index), "bytes": index.stat().st_size}
    for key in (index_path,):
        require(old_files.get(key) == {**paths[key], "mode": 0o644}, "Retained notice index differs from payload")
    rows = json.loads(index.read_text())
    require(isinstance(rows, list) and rows, "Missing retained dependency notices")
    for row in rows:
        require(isinstance(row.get("files"), list) and row["files"], "Invalid retained notice row")
        for entry in row["files"]:
            rel = entry["path"]
            require(rel.startswith("share/dependency-notices/") and PurePosixPath(rel).as_posix() == rel
                    and ".." not in PurePosixPath(rel).parts, "Invalid retained notice path")
            name = prefix + rel
            identity = old_files.get(name)
            require(isinstance(identity, dict) and identity.get("sha256") == entry["sha256"]
                    and identity.get("mode") == 0o644 and type(identity.get("bytes")) is int
                    and identity["bytes"] > 0 and name not in paths, "Retained notice file differs from payload")
            paths[name] = {"sha256": identity["sha256"], "bytes": identity["bytes"]}
    require({name for name in old_files if name.startswith(prefix + "share/dependency-notices/")}
            == {name for name in paths if name.startswith(prefix + "share/dependency-notices/")},
            "Unindexed retained dependency notice")
    project = {}
    for name in ("LICENSE", "NOTICE", "THIRD_PARTY_LICENSES.md"):
        key = prefix + "share/" + name
        identity = old_files.get(key)
        require(isinstance(identity, dict) and identity.get("mode") == 0o644
                and type(identity.get("bytes")) is int and identity["bytes"] > 0
                and HEX.fullmatch(identity.get("sha256", "")) is not None, "Missing retained project grant")
        project[name] = paths[key] = {"sha256": identity["sha256"], "bytes": identity["bytes"]}
    observed = {}
    with gzip.open(check(root / "mtree", pin["mtree_sha256"]), "rt", encoding="utf-8") as stream:
        for line in stream:
            parts = line.split()
            if not parts or not parts[0].startswith("./") or parts[0][2:] not in paths:
                continue
            name = parts[0][2:]
            fields = dict(x.split("=", 1) for x in parts[1:] if "=" in x)
            require(name not in observed and fields.get("size", "").isdecimal(), "Invalid retained notice MTREE row")
            observed[name] = {"sha256": fields.get("sha256digest"), "bytes": int(fields["size"])}
    require(observed == paths, "Retained notice evidence differs from exact installed MTREE")
    return rows, project


def canonical_notice_rows(rows: list[dict]) -> list[str]:
    # Cargo path package IDs can change label directories between physical
    # checkouts. Compare full package/source/license metadata and each actual
    # license filename/digest instead of mistaking a path hash for provenance.
    out = []
    for row in rows:
        fields = {k: v for k, v in row.items() if k != "files"}
        fields["files"] = sorted((PurePosixPath(f["path"]).name.split("-", 1)[-1], f["sha256"])
                                 for f in row["files"])
        out.append(json.dumps(fields, sort_keys=True, separators=(",", ":")))
    return sorted(out)


def verify_retained_notice_closure(notices: Path, evidence: tuple[list[dict], dict]) -> None:
    old, project = evidence
    current = json.loads(physical(notices / "share/dependency-notices.json").read_text())
    require(canonical_notice_rows(current) == canonical_notice_rows(old),
            "New account release and retained Rust binary notice closures differ")
    for name, pin in project.items():
        path = check(notices / "share" / name, pin["sha256"])
        require(path.stat().st_size == pin["bytes"], "Retained project grant differs")


def assemble(args) -> None:
    # The external reviewed build receipt fixes every input manifest digest.
    # This packager never claims a checksum is evidence of runtime acceptance.
    receipt = json.loads(check(args.input, args.input_sha256).read_text())
    require(isinstance(receipt, dict) and receipt.get("format") in (FORMAT, *RETAINED_FORMATS)
            and receipt.get("target") == TARGET, "Unexpected input format/target")
    expected = {"format", "source_commit", "source_tree", "target", "pkgrel",
                "cargo_lock_sha256", "metadata_sha256", "selected_graph_sha256", "binaries",
                "unit_sha256", "wake_unit_sha256", "wake_script_sha256", "ui"}
    if receipt["format"] in RETAINED_FORMATS:
        expected.add("retained_package")
    account_ui = client_package_format(receipt)
    production = receipt["format"] in PRODUCTION_FORMATS
    if production:
        expected.update({"production_tree_sha256", "release_artifacts_sha256"})
        if not account_ui:
            expected.add("release_provider")
    exact_keys(receipt, expected, "qualified input")
    for name in ("source_commit", "source_tree"):
        require(isinstance(receipt[name], str) and GIT_ID.fullmatch(receipt[name]) is not None,
                "Invalid source identity")
    require(type(receipt["pkgrel"]) is int and 1 <= receipt["pkgrel"] <= 999999, "Invalid package release")
    check(ROOT / "Cargo.lock", receipt["cargo_lock_sha256"])
    metadata = json.loads(check(args.metadata, receipt["metadata_sha256"]).read_text())
    collector = load_collector()
    if production:
        require(args.production_tree is not None and args.release_artifacts is not None, "Missing actual production graph evidence")
        selected, graph, binaries = production_graph(metadata, directory(args.vendor),
            check(args.production_tree, receipt["production_tree_sha256"]).read_text(),
            check(args.release_artifacts, receipt["release_artifacts_sha256"]).read_text(),
            product_release_binaries(receipt))
        verify_release_binaries(binaries, receipt)
    else:
        require(args.production_tree is None and args.release_artifacts is None, "Unexpected production evidence for legacy receipt")
        selected, graph = selected_graph(metadata, directory(args.vendor), collector)
    require(graph == receipt["selected_graph_sha256"], "Selected graph differs from qualified receipt")
    binary_identities(receipt, args.retained_package_metadata)
    retained_notices = retained_notice_proof(args.retained_package_metadata, receipt) if account_ui else None
    ui = receipt["ui"]
    exact_keys(ui, {"commit", "tree", "notice_files"}, "shared UI identity")
    for key in ("commit", "tree"):
        require(isinstance(ui[key], str) and GIT_ID.fullmatch(ui[key]) is not None, "Invalid shared UI identity")
    require(ui["notice_files"] == UI_GRANTS, "Exact selected shared UI root/module license grants required")
    artifacts = directory(args.artifacts)
    ui_root = directory(args.ui_root)
    verify_ui_selection(ROOT / "desktop-native/shared-ui.pin", ui_root, ui)
    parent = directory(args.output.parent)
    require(args.output == parent / args.output.name and not args.output.exists() and not args.output.is_symlink(),
            "Choose a new output directory")
    args.output.mkdir(mode=0o700)
    marker = args.output / "INCOMPLETE"
    marker.write_text("Native desktop packaging not completed; do not install.\n")
    payload = args.output / "payload"
    payload.mkdir(mode=0o755)
    for name in package_binaries(receipt):
        row = receipt["binaries"][name]
        path = physical(artifacts / name)
        require(type(row["bytes"]) is int and row["bytes"] > 64 and path.stat().st_size == row["bytes"],
                "Invalid binary size")
        safe_copy(collector, path, payload / "usr/bin" / name, row["sha256"], 0o755, elf=True)
    # User units and wake script are just files; no daemon-reload, enable,
    # preset, dependency link, account material, or invocation.
    stage_service_payload(collector, payload, receipt)
    collector.copy(SOURCE / "native-desktop.desktop", payload / "usr/share/applications/centeral.desktop")
    collector.copy(ROOT / "desktop-native/centeral-desktop.svg", payload / "usr/share/icons/hicolor/scalable/apps/centeral.svg")
    notices = args.output / "notices"
    collector.package_project_notices(notices)
    collector.package_selected_dependency_notices(selected, notices)
    if retained_notices is not None:
        verify_retained_notice_closure(notices, retained_notices)
    # Retain verbatim actual public UI grants/attribution, by explicitly
    # reviewed source relative paths and digest, never a guessed license.
    for n, (relative, digest) in enumerate(sorted(ui["notice_files"].items())):
        grant = relative_pin(ui_root, relative)
        require(relative == "qt/licenses/MyVid-MIT.txt" or grant.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT")),
                "Non-license/notice input to shared UI grants")
        safe_copy(collector, grant, notices / "share/ui" / f"{n:02d}-{grant.name}", digest)
    licenses = payload / "usr/share/licenses" / PACKAGE
    relocate_notices(notices, licenses)
    # The build lane intentionally uses umask 077. Installed package parent
    # directories must nevertheless be traversable by the unprivileged user.
    for path in [payload, *sorted(payload.rglob("*"))]:
        if stat.S_ISDIR(path.lstat().st_mode):
            path.chmod(0o755)
    # Public receipt ships only source IDs, hashes, dependency names/licenses
    # and installed payload identities, never host paths or local account state.
    files = {}
    for path in sorted(payload.rglob("*")):
        if path.is_dir():
            continue
        files[path.relative_to(payload).as_posix()] = {"sha256": sha(path), "bytes": path.stat().st_size,
                                                      "mode": stat.S_IMODE(path.stat().st_mode)}
    runtime_deps = PRODUCTION_RUNTIME_DEPS if production else RUNTIME_DEPS
    payload_format = receipt["format"].replace("-prebuilt.", "-payload.")
    manifest = {**receipt, "format": payload_format,
                "package": PACKAGE, "runtime_dependencies": runtime_deps, "files": files}
    manifest_path = licenses / "payload-manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    manifest_path.chmod(0o644)
    # makepkg sees a single immutable prebuilt source archive. Standard
    # packaging only (not compilation); no subsequent install is performed.
    archive = args.output / "centeral-native-prebuilt.tar.gz"
    make_payload_archive(payload, archive)
    template = physical(SOURCE / "native-desktop.PKGBUILD.in").read_text()
    require(template.count("@PAYLOAD_SHA256@") == template.count("@PKGREL@") == 1, "Invalid PKGBUILD template")
    recipe = template.replace("@PAYLOAD_SHA256@", sha(archive)).replace("@PKGREL@", str(receipt["pkgrel"]))
    if production:
        require(recipe.count(RUNTIME_DEPS[-1]) == 1, "Invalid runtime dependency template")
        recipe = recipe.replace(RUNTIME_DEPS[-1], PRODUCTION_RUNTIME_DEPS[-1])
    (args.output / "PKGBUILD").write_text(recipe)
    (args.output / "qualification-input.sha256").write_text(args.input_sha256 + "\n")
    marker.unlink()
    print("NATIVE_PREBUILT_PACKAGING_READY (no build, install, startup or account mutation)")


def elf_role(path: Path, *, library: bool) -> None:
    # ET_DYN alone is insufficient: PIE executable and shared library use it.
    # Only the launcher must have PT_INTERP, and it must not link Qt.
    with physical(path).open("rb") as stream:
        header = stream.read(64)
        require(len(header) == 64 and header[:7] == b"\x7fELF\x02\x01\x01",
                "Expected native ELF64 LE")
        kind, machine = struct.unpack_from("<HH", header, 16)
        offset, = struct.unpack_from("<Q", header, 32)
        entry_size, count = struct.unpack_from("<HH", header, 54)
        require(machine == 62 and kind in (2, 3) and entry_size == 56 and count <= 128
                and offset + entry_size * count <= path.stat().st_size,
                "Invalid native ELF program table")
        stream.seek(offset)
        types = [struct.unpack_from("<I", stream.read(entry_size))[0] for _ in range(count)]
    require((kind == 3 and 3 not in types) if library else 3 in types,
            "Wrong executable/shared-library ELF role")
    dynamic = subprocess.run(["readelf", "-dW", str(path)], check=True,
                             capture_output=True, text=True).stdout
    dependencies = re.findall(r"Shared library: \[([^\]]+)\]", dynamic)
    if library:
        require(any(dep.startswith("libQt6Widgets") for dep in dependencies),
                "Desktop library does not use expected Qt Widgets ABI")
        symbols = subprocess.run(["readelf", "--dyn-syms", "--wide", str(path)],
                                 check=True, capture_output=True, text=True).stdout
        require(any(" GLOBAL " in row and (" DEFAULT " in row or " PROTECTED " in row)
                    and " UND " not in row and row.endswith(" mysync_ui_main_v2") for row in symbols.splitlines()),
                "Desktop library lacks exported MySync entrypoint")
    else:
        require(not any("Qt6" in dep for dep in dependencies), "Headless executable links Qt")


def postlink_load_identity(path: Path):
    """ELF64 native load identity, allowing only section-table metadata change."""
    data = physical(path).read_bytes()
    require(data[:7] == b"\x7fELF\x02\x01\x01" and len(data) >= 64, "Invalid post-link ELF")
    kind,machine,version,entry,phoff,shoff,flags,ehsize,phentsize,phnum,shentsize,shnum,shstrndx = struct.unpack_from("<HHIQQQIHHHHHH",data,16)
    require(kind == 3 and machine == 62 and version == 1 and ehsize == 64 and phentsize == 56
            and 0 < phnum <= 128 and phoff + phnum*phentsize <= len(data), "Invalid post-link program table")
    program = [struct.unpack_from("<IIQQQQQQ",data,phoff+i*phentsize) for i in range(phnum)]
    require(any(p[0] == 1 and p[1]&1 for p in program) and any(p[0] == 3 for p in program),
            "Post-link executable lacks mapped code or interpreter")
    normalized = bytearray(data)
    normalized[40:48] = b"\0"*8 # e_shoff
    normalized[58:64] = b"\0"*6 # only section table metadata
    loads=[]
    for typ,pflags,offset,vaddr,paddr,filesz,memsz,align in program:
        if typ != 1:
            continue
        require(offset+filesz <= len(data) and filesz <= memsz, "Invalid post-link load range")
        loads.append({"offset":offset,"virtual":vaddr,"file_bytes":filesz,"memory_bytes":memsz,
                      "flags":pflags,"alignment":align,
                      "normalized_sha256":hashlib.sha256(normalized[offset:offset+filesz]).hexdigest()})
    return bytes(normalized[:64]),program,loads


POSTLINK_RAW_FILES={"terminal","cgroup-final","cgroup-limits","host-swap-before","host-swap-after",
    "source-before","source-after-final","profile-admission.txt","normal-feature-tree.txt","normal-metadata.json",
    "normal-release-artifacts.jsonl","normal-release.stderr","raw-dynamic.txt","raw-dynsym.txt","raw-loader.txt",
    "raw-notes.txt","raw-program-headers.txt","raw-sections.txt","raw-version-info.txt","raw-actual-release.json",
    "external-observer-result.txt"}



# The second producer format preserves actual cold-graph receipts rather than
# manufacturing the older runner's source-before/source-after log filenames.
POSTLINK_V2_ORIGINAL_RESULTS = {"terminal", "memory-before", "memory-after", "peak-after",
    "swap-before", "swap-after", "swap-report.json", "watcher.json", "normal-feature-tree.txt",
    "normal-metadata.json", "normal-release-artifacts.jsonl", "normal-release.stderr"}
POSTLINK_V2_PLAN_FILES = {"mount-build.sh", "verify-archives.py", "expected-archives.json",
    "archive-preflight.txt", "archive-expanded.txt", "graph.txt", "graph.stderr",
    "expected-artifacts.json", "verify-release-cgu8.py", "verify-artifacts.py", "watch.py",
    "report-swap.py", "verify-closure.py", "client-exports.txt", "run.sh", "prior-release-pins.sha256"}
POSTLINK_RAW_FILES_V2 = POSTLINK_V2_ORIGINAL_RESULTS | {"raw-loader.txt", "raw-actual-release.json",
    "producer-raw.sha256", "producer-plan/strict.sha256", "source-tracked-tree", "source-commit-object"} | {
    "producer-plan/" + n for n in POSTLINK_V2_PLAN_FILES}


def postlink_manifest_rows(manifest: Path) -> dict[str, str]:
    rows={}
    for line in manifest.read_text().splitlines():
        digest,sep,name=line.partition("  ")
        require(sep=="  " and HEX.fullmatch(digest) is not None and name and name not in rows
                and "\\" not in name,"Invalid raw compiler manifest row")
        rows[name]=digest
    return rows


def postlink_v2_source_identity(tree_file: Path, commit_file: Path, receipt: dict) -> None:
    """Recompute actual staged tracked Git blob/tree and commit identities."""
    def oid(kind: bytes, data: bytes) -> str:
        return hashlib.sha1(kind+b" "+str(len(data)).encode()+b"\0"+data).hexdigest()
    commit=commit_file.read_bytes()
    require(oid(b"commit",commit)==receipt["source_commit"] and
            commit.startswith(b"tree "+receipt["source_tree"].encode()+b"\n"),"V2 source commit identity differs")
    tree={}
    rows=tree_file.read_bytes().split(b"\0")
    require(rows[-1]==b"" and len(rows)>1,"Invalid V2 tracked tree")
    for row in rows[:-1]:
        meta,sep,name=row.partition(b"\t")
        fields=meta.split(b" ")
        require(sep==b"\t" and len(fields)==3 and fields[0] in (b"100644",b"100755")
                and fields[1]==b"blob" and re.fullmatch(rb"[0-9a-f]{40}",fields[2]) is not None,
                "Invalid V2 tracked source row")
        parts=name.split(b"/")
        require(all(x not in (b"",b".",b"..") for x in parts),"Unsafe V2 tracked source path")
        current=tree
        for part in parts[:-1]:
            current=current.setdefault(part,{})
            require(isinstance(current,dict),"V2 tracked file/directory conflict")
        require(parts[-1] not in current,"Duplicate V2 tracked path")
        file=relative_pin(ROOT,name.decode("utf-8"))
        data=file.read_bytes()
        require(oid(b"blob",data).encode()==fields[2] and
                bool(file.stat().st_mode&0o100)==(fields[0]==b"100755"),"V2 tracked source bytes or mode differ")
        current[parts[-1]]=(fields[0],bytes.fromhex(fields[2].decode()))
    def tree_oid(entries):
        data=bytearray()
        for name,value in sorted(entries.items(),key=lambda item:item[0]+(b"/" if isinstance(item[1],dict) else b"")):
            mode,digest=(b"40000",bytes.fromhex(tree_oid(value))) if isinstance(value,dict) else value
            data.extend(mode+b" "+name+b"\0"+digest)
        return oid(b"tree",bytes(data))
    require(tree_oid(tree)==receipt["source_tree"],"V2 recomputed source tree differs")


def verify_postlink_v2_original(root: Path, entries: dict, receipt: dict, raw: Path, host: Path) -> None:
    original=postlink_manifest_rows(root/"producer-raw.sha256")
    require(set(original)=={"results/"+n for n in POSTLINK_V2_ORIGINAL_RESULTS} |
            {"target/release/mysync","target/.rustc_info.json"},"V2 actual producer manifest paths differ")
    require(all(original["results/"+n]==entries[n] for n in POSTLINK_V2_ORIGINAL_RESULTS)
            and original["target/release/mysync"]==sha(raw) and original["target/.rustc_info.json"]==sha(host),
            "V2 original producer manifest content differs")
    plan=postlink_manifest_rows(root/"producer-plan/strict.sha256")
    require(set(plan)==POSTLINK_V2_PLAN_FILES and all(plan[n]==entries["producer-plan/"+n] for n in plan)
            and plan["graph.txt"]==entries["normal-feature-tree.txt"],"V2 sealed producer plan differs")
    actual=json.loads((root/"raw-actual-release.json").read_text())
    require(actual.get("producer_raw_manifest_sha256")==entries["producer-raw.sha256"]
            and actual.get("producer_plan_sha256")==entries["producer-plan/strict.sha256"]
            and actual.get("source_tracked_tree_sha256")==entries["source-tracked-tree"],"V2 raw/source plan identity differs")
    require((root/"terminal").read_text()=="1\n" and
            (root/"memory-before").read_bytes()==(root/"memory-after").read_bytes(),
            "V2 original terminal/memory events differ")
    peak=(root/"peak-after").read_text().splitlines()
    require(len(peak)==3 and all(v.isdecimal() for v in peak) and peak[1:]==["0","0"],
            "V2 owned scope swap/peak receipt differs")
    report=json.loads((root/"swap-report.json").read_text())
    watcher=json.loads((root/"watcher.json").read_text())
    require(report.get("watcher")==watcher and watcher.get("stop_reason")=="" and
            report.get("global_before",0)<=report.get("global_after",-1) and
            report.get("global_delta_pages")==report["global_after"]-report["global_before"] and
            report.get("global_delta_bytes")==report["global_delta_pages"]*watcher["page_bytes"] and
            (root/"swap-before").read_text()==f"pswpout {report['global_before']}\n" and
            (root/"swap-after").read_text()==f"pswpout {report['global_after']}\n",
            "V2 host swap receipt differs")
    postlink_v2_source_identity(root/"source-tracked-tree",root/"source-commit-object",receipt)


# Successful warm producer; v1/v2 continue to verify their original receipts.
POSTLINK_V3_RESULTS = {"final-inputs.log","memory-after","memory-before","mounted-before.txt",
    "normal-metadata.json","normal-release-artifacts.jsonl","normal-release.stderr","peak-after",
    "pswpout-after","pswpout-before","raw-dynamic.txt","raw-loader.txt","raw-release.json",
    "raw-sections.txt","raw-version-info.txt","rustc-root-centeral.json","rustc-root-mysync.json",
    "rustc-wrapper.jsonl","terminal"}
POSTLINK_V3_PLAN = {"PLAN.md","prior-pins.sha256","retained-artifacts.json","root-commands.json",
    "normal-wrapper.py","mount.sh","run.sh","verify-mounted.py","verify-retained-host.py",
    "verify-build.py","verify-archives.py","expected-archives.json","archive-expanded.txt","graph.txt",
    "graph.stderr","expected-artifacts.json","verify-closure.py","client-exports.txt"}
POSTLINK_V3_GUARD = {"child-after.json","child-before.json","child-identity.json","child-terminal",
    "host-samples.jsonl","outer-result.json","unit.log"}
POSTLINK_RAW_FILES_V3 = POSTLINK_V3_RESULTS | {
    "producer-actual.sha256","prior-producer-artifacts.jsonl","prior-producer-raw.sha256","source-tracked-tree","source-commit-object",
    "producer-plan/strict.sha256","source-plan.sha256","guard-plan.sha256","guard-ro.sha256",
    "prior-focused-actual.sha256","prior-old-strip-actual.sha256"
} | {"producer-plan/"+n for n in POSTLINK_V3_PLAN} | {"guardian-actual/"+n for n in POSTLINK_V3_GUARD}


V3_PRODUCER_PATH="../../resource-compact-normal-warm-status-held.fnrgk6h5"
V3_ORIGINAL_ROLES={
    V3_PRODUCER_PATH+"/strict.sha256":("producer-plan/strict.sha256","50b26938ec782124e0cc16ef36aa73ad0b5ac0234af78de75e2b84b7bf64ef89"),
    "../../resource-compact-normal-release-source-held.7o4m922z/source.sha256":("source-plan.sha256","3ab337184ba6756583d66aa5975e83502b880622d0198d59bf8e16d26d6ee539"),
    "../../resource-compact-legal-fresh-psi-guardian-held.0f25vt5x/actual-build/actual.sha256":("prior-focused-actual.sha256","6475332ca6ea4120deb5bff6a0624b58a6f663b334c2830ab09a7f806b648be1"),
    "../../canonical-device-normal-postlink-relocation-held.LhYQtWJp/actual/actual.sha256":("prior-old-strip-actual.sha256","212b0e09557f59e8ef32252da8dc976337813acdd48e83e541f6180e1a8a6bae")
}

def warm_v3_original_mapping(original: dict) -> dict:
    """Map only original receipt path classes, never arbitrary same-hash files."""
    out={};producer_dirs=set()
    for name,digest in original.items():
        p=PurePosixPath(name);parts=p.parts
        require(not p.is_absolute(),"V3 original manifest path form differs")
        if name=="../strict.sha256":mapped="guard-plan.sha256"
        elif name=="../actual-preflight/strict.sha256":mapped="guard-ro.sha256"
        elif name in V3_ORIGINAL_ROLES:
            mapped,expected_digest=V3_ORIGINAL_ROLES[name]
            require(digest==expected_digest,"V3 exact original role digest differs")
            if mapped=="producer-plan/strict.sha256":producer_dirs.add(parts[2])
        elif len(parts)==5 and parts[4] in POSTLINK_V3_RESULTS and name==V3_PRODUCER_PATH+"/actual/"+parts[4]:
            mapped=parts[4];producer_dirs.add(parts[2])
        elif name==V3_PRODUCER_PATH+"/target-upper/release/mysync":
            mapped="@raw";producer_dirs.add(parts[2])
        elif len(parts)==1 and parts[0] in POSTLINK_V3_GUARD and name=="./"+parts[0]:mapped="guardian-actual/"+parts[0]
        else:raise ValueError("V3 unrecognized original receipt row")
        require(mapped not in out,"V3 duplicate original evidence mapping")
        out[mapped]=digest
    expected=POSTLINK_V3_RESULTS | {"producer-plan/strict.sha256","source-plan.sha256","guard-plan.sha256",
        "guard-ro.sha256","prior-focused-actual.sha256","prior-old-strip-actual.sha256","@raw"} | {
        "guardian-actual/"+n for n in POSTLINK_V3_GUARD}
    require(set(out)==expected and len(producer_dirs)==1,"V3 original receipt inventory or producer root differs")
    return out


def verify_postlink_v3_warm(root: Path, entries: dict, receipt: dict, release: dict,
                            raw: Path, host: Path, row: dict) -> None:
    check(root/"producer-actual.sha256","c476689b72babdf95ca1420ceadd37fe9ca3dca1d705b5557696272edbd8c302")
    original=warm_v3_original_mapping(postlink_manifest_rows(root/"producer-actual.sha256"))
    require(all(v==(sha(raw) if k=="@raw" else entries[k]) for k,v in original.items()),
            "V3 actual original receipt bytes differ")
    plan=postlink_manifest_rows(root/"producer-plan/strict.sha256")
    require(set(plan)==POSTLINK_V3_PLAN and all(plan[n]==entries["producer-plan/"+n] for n in plan),
            "V3 warm producer plan differs")
    source_plan=postlink_manifest_rows(root/"source-plan.sha256")
    require(source_plan.get("tracked-tree")==entries["source-tracked-tree"],"V3 original source tracked-tree evidence differs")
    original_prior=postlink_manifest_rows(root/"prior-producer-raw.sha256")
    prior_pins=postlink_manifest_rows(root/"producer-plan/prior-pins.sha256")
    prior_rows=[v for k,v in prior_pins.items() if PurePosixPath(k).name=="raw.sha256"]
    require(prior_rows==[entries["prior-producer-raw.sha256"]] and
        original_prior.get("results/normal-release-artifacts.jsonl")==entries["prior-producer-artifacts.jsonl"],
        "V3 previous actual dependency producer evidence differs")
    postlink_v2_source_identity(root/"source-tracked-tree",root/"source-commit-object",receipt)
    actual=json.loads((root/"raw-release.json").read_text())
    require(actual["source_commit"]==receipt["source_commit"] and actual["source_tree"]==receipt["source_tree"]
        and actual["sha256"]==sha(raw) and actual["bytes"]==raw.stat().st_size
        and actual["actual_artifacts"]==186 and actual["actual_dependency_fresh"]==184
        and actual["root_nonfresh"]==2 and actual["test_hook_markers_absent"] is True,
        "V3 actual successful raw release differs")
    require((root/"terminal").read_text()=="0\n" and (root/"memory-before").read_bytes()==(root/"memory-after").read_bytes()
        and (root/"peak-after").read_text().splitlines()[1:]==["0","0"],"V3 actual terminal or resource proof differs")
    guard=json.loads((root/"guardian-actual/outer-result.json").read_text())
    ident=json.loads((root/"guardian-actual/child-identity.json").read_text())
    require(guard["transport_status"]==0 and guard["guard_stop"] is None and guard["resource_status"]=="pass"
        and guard["owner"]==ident and (root/"guardian-actual/child-terminal").read_text()=="0\n"
        and all(guard[k]=={"LoadState":"not-found","ActiveState":"inactive","InvocationID":"","ControlGroup":""} for k in ("retire0","retire1")),
        "V3 actual owned guard/retirement differs")
    require(int((root/"pswpout-after").read_text())-int((root/"pswpout-before").read_text())==80,"V3 actual host swap delta differs")
    state=ident["state"]
    group="/user.slice/user-1000.slice/user@1000.service/app.slice/mysync-compact-normal-ztqpyy_4.scope"
    require(ident["unit"]=="mysync-compact-normal-ztqpyy_4.scope" and ident["pid"]>0
        and state["ControlGroup"]==group and state["LoadState"]=="loaded" and state["ActiveState"]=="active"
        and re.fullmatch(r"[0-9a-f]{32}",state["InvocationID"]) is not None and int(state["InvocationID"],16)>0
        and ident["limits"]=={"RuntimeMaxUSec":1800000000,"TimeoutStopUSec":15000000,"RuntimeRandomizedExtraUSec":0},
        "V3 actual invocation identity or deadline differs")
    before=json.loads((root/"guardian-actual/child-before.json").read_text());after=json.loads((root/"guardian-actual/child-after.json").read_text())
    same=("pid","unit","cgroup","process_cgroup","cpu_affinity","no_new_privs","memory_max","memory_swap_max","cpu_max","pids_max","memory_events")
    require(all(before[k]==after[k] for k in same) and before["pid"]==ident["pid"] and
        before["process_cgroup"]=="0::"+ident["state"]["ControlGroup"] and before["cpu_affinity"]=="8" and before["no_new_privs"]=="1"
        and before["memory_max"]==6*1024**3 and before["memory_swap_max"]==0 and before["cpu_max"]=="100000 100000"
        and before["unit"]==ident["unit"] and before["cgroup"]=="/sys/fs/cgroup"+group
        and before["pids_max"]=="512" and set(before["memory_events"])=={"low","high","max","oom","oom_kill","oom_group_kill","sock_throttled"}
        and all(v==0 for v in before["memory_events"].values()) and before["swap_current"]==before["swap_peak"]==after["swap_current"]==after["swap_peak"]==0
        and 0<before["memory_peak"]<=after["memory_peak"]<=before["memory_max"],"V3 actual owned before/after resources differ")

    commands=json.loads((root/"producer-plan/root-commands.json").read_text())
    require(set(commands)=={"centeral","mysync"} and commands==actual["root_commands"],"V3 actual root command identity differs")
    import shlex
    tick=chr(96)
    logs=[shlex.split(l.split(tick,2)[1]) for l in (root/"normal-release.stderr").read_text().splitlines()
          if "Running "+tick in l and "/toolchain/bin/rustc " in l]
    require(len(logs)==2 and {tuple(x) for x in logs}=={tuple(["/proof/normal-wrapper.py"]+x) for x in commands.values()},
        "V3 actual root wrapper commands differ")
    wrapper=[json.loads(l) for l in (root/"rustc-wrapper.jsonl").read_text().splitlines()]
    root_logs=[x for x in wrapper if x["kind"]=="normal-root"]
    require(len(root_logs)==2 and {x["crate"] for x in root_logs}==set(commands) and all(x["argv"]==commands[x["crate"]] for x in root_logs)
        and len(wrapper)==5
        and [x["argv"] for x in wrapper if x["kind"]=="metadata-version"]==[["/toolchain/bin/rustc","-vV"]]*2
        and [x["argv"] for x in wrapper if x["kind"]=="metadata-target"]==[["/toolchain/bin/rustc","-","--crate-name","___","--print=file-names","--crate-type","bin","--crate-type","rlib","--crate-type","dylib","--crate-type","cdylib","--crate-type","staticlib","--crate-type","proc-macro","--print=sysroot","--print=split-debuginfo","--print=crate-name","--print=cfg","-Wwarnings"]],
        "V3 actual wrapper compiler inventory differs")
    for n,c in commands.items():
        require(json.loads((root/("rustc-root-"+n+".json")).read_text())=={"crate":n,"argv":c}
            and "--test" not in c and "opt-level=3" in c and "codegen-units=8" in c and "strip=debuginfo" in c,
            "V3 actual effective root command differs")
    flags={n:["-C "+c[i+1] for i in range(len(c)-1) if c[i]=="-C" and re.fullmatch(r"(?:opt-level=\S+|codegen-units=\S+|(?:linker-plugin-)?lto(?:=\S+)?|strip=\S+|link-arg=-Wl,-z,pack-relative-relocs)",c[i+1])] for n,c in commands.items()}
    require(flags==release.get("root_rustc_flags") and release.get("cached_dependency_artifacts")==184,"V3 actual root flags or cached count differs")
    def load_artifacts(path):
        records=[json.loads(l) for l in path.read_text().splitlines() if l.startswith("{")]
        require([x.get("success") for x in records if x.get("reason")=="build-finished"]==[True],"V3 Cargo failure")
        rs=[x for x in records if x.get("reason")=="compiler-artifact"]
        result={}
        for x in rs:
            k=json.dumps([x["package_id"],x["target"]["name"],x["target"]["kind"],x["profile"],sorted(x["features"])],sort_keys=True)
            require(k not in result and x["filenames"] and len(x["filenames"])==len(set(x["filenames"])),"V3 duplicate Cargo artifact identity")
            result[k]=x
        return result
    new=load_artifacts(root/"normal-release-artifacts.jsonl");old=load_artifacts(root/"prior-producer-artifacts.jsonl")
    require(len(new)==len(old)==186 and new.keys()==old.keys() and sum(x["fresh"] is True for x in new.values())==184,"V3 exact warm artifact inventory differs")
    roots=[x for x in new.values() if x["package_id"]=="path+file:///work/centeral#0.1.0" and x["target"]["name"] in ("centeral","mysync")]
    require(len(roots)==2 and {x["target"]["name"] for x in roots}=={"centeral","mysync"} and row in roots and row["target"]["name"]=="mysync","V3 actual selected root differs")
    for k,x in new.items():
        require(x["filenames"]==old[k]["filenames"] and x.get("executable")==old[k].get("executable") and x["fresh"] is (x not in roots),
                "V3 actual ordered Fresh dependency paths differ")
    retained=json.loads((root/"producer-plan/retained-artifacts.json").read_text())
    expected={f.removeprefix("/build/") for x in old.values() for f in x["filenames"]}
    require(len(retained)==len(expected)==340 and {x["path"] for x in retained}==expected and sum(x["root"] for x in retained)==3
        and all(HEX.fullmatch(x["sha256"]) is not None for x in retained),"V3 retained artifact hashes differ")
    require(entries["normal-metadata.json"]==receipt["metadata_sha256"] and entries["producer-plan/graph.txt"]==receipt["production_tree_sha256"]
        and entries["normal-release-artifacts.jsonl"]==receipt["release_artifacts_sha256"]
        and entries["raw-loader.txt"]==release.get("raw_loader_sha256") and sha(host)==receipt["native_host_info_sha256"],
        "V3 source/graph/host receipt differs")


# Current successful normal warm producer. Unlike the historical V3
# exact recipe, this format binds the actual guardian's enumerated receipt
# and lets verified Cargo rows determine the real fresh count.
POSTLINK_V4_RESULTS={"guardian-ack.json","child-identity.json","child-before.json","child-after.json",
    "child-terminal","host-samples.jsonl","outer-result.json","unit.log","preflight.log","postflight.log",
    "mounted-before.log","mounted-after.log","graph.txt","graph-verification.log","normal-release-artifacts.jsonl",
    "normal-release.stderr","normal-metadata.json","rustc-wrapper.jsonl","rustc-root-centeral_sdk.json",
    "rustc-root-centeral.json","rustc-root-mysync.json","artifact-verification.log","raw-release.json",
    "raw-dynamic.txt","raw-sections.txt","raw-version-info.txt","raw-loader.txt","binary.sha256"}
POSTLINK_V4_PLAN={"outer.py","child.sh","fresh_psi.py","java_pressure.py","resource-policy-v5.py",
    "diagnostics-fixture.py","diagnostics-fixture.log","java-pressure-fixture.py","java-pressure-fixture.log",
    "policy-fixture.py","policy-fixture.log","normal-wrapper.py","verify-mounted.py","verify-build.py",
    "retained-artifacts.json","graph.txt","archive-expanded.txt","expected-archives.json","verify-archives.py",
    "root-commands.json","tracked-tree","run-phase.sh","prior-pins.sha256"}
POSTLINK_RAW_FILES_V4=POSTLINK_V4_RESULTS|{"producer-actual.sha256","producer-plan/guardian.sha256",
    "prior-producer-artifacts.jsonl","source-commit-object","strip-actual.sha256","strip-plan/strict.sha256",
    "strip-plan/prior-pins.sha256"}|{"producer-plan/"+name for name in POSTLINK_V4_PLAN}

# V5 keeps the exact normal producer contract with a separately qualified
# changed dependency closure; V4 remains strict to its prior three units.
V5_DIRTY={"centeral","centeral_core","centeral_sdk","hyperbee","hyperdrive_rs","mysync","peeroxide","peeroxide_dht"}
V5_SEEDS={"centeral","centeral_sdk","mysync","peeroxide_dht"}
POSTLINK_V5_RESULTS=POSTLINK_V4_RESULTS|{"rustc-root-"+n+".json" for n in V5_DIRTY}|{"archive-expanded-actual.txt","namespace-terminal"}
POSTLINK_V5_PLAN=POSTLINK_V4_PLAN|{"PLAN.md","dirty-closure.json","mount-readonly-proof.sh","prior-artifacts.jsonl","readonly-mounted.log","verify-prior.py","inside.sh"}
POSTLINK_RAW_FILES_V5=POSTLINK_V5_RESULTS|{"producer-actual.sha256","producer-plan/guardian.sha256","prior-producer-artifacts.jsonl",
    "prior-producer-plan.sha256","prior-producer-actual.sha256","prior-producer-retained.json","source-commit-object",
    "strip-actual.sha256","strip-plan/strict.sha256","strip-plan/prior-pins.sha256"}|{"producer-plan/"+name for name in POSTLINK_V5_PLAN}
def declared_v5_dirty(closure:dict,old:list[dict])->set[str]:
    from collections import Counter
    exact_keys(closure,{"seeds","dirty","fingerprints","edges"},"V5 declared closure")
    require(set(closure["seeds"])==V5_SEEDS and len(closure["seeds"])==len(V5_SEEDS),"V5 exact changed source seeds differ")
    counts=Counter(x["target"]["name"] for x in old if x["target"]["kind"]!=["custom-build"])
    require(not any(x["target"]["kind"]==["custom-build"] and x["package_id"].startswith("path+") for x in old),"V5 unqualified path build script")
    rows=closure["fingerprints"]
    require(set(rows)==set(counts) and all(len(rs)==counts[n] for n,rs in rows.items()),"V5 prior fingerprint unit inventory differs")
    paths=set()
    for refs in rows.values():
        for r in refs:
            exact_keys(r,{"path","sha256","deps"},"V5 prior fingerprint")
            p=PurePosixPath(r["path"])
            require(not p.is_absolute() and ".." not in p.parts and p.parts[:2]==("release","build")
                and p.parent.name=="fingerprint" and p.suffix==".json" and p not in paths
                and HEX.fullmatch(r["sha256"]) is not None and isinstance(r["deps"],list)
                and all(isinstance(d,str) for d in r["deps"]),"V5 prior fingerprint identity differs")
            paths.add(p)
    dirty=set(V5_SEEDS)
    while True:
        more=dirty|{n for n,refs in rows.items() if any(set(r["deps"])&dirty for r in refs)}
        if more==dirty:break
        dirty=more
    require(dirty==V5_DIRTY and sorted(dirty)==closure["dirty"] and all(counts[n]==1 for n in dirty)
        and closure["edges"]=={n:sorted(set(rows[n][0]["deps"])&dirty) for n in dirty},"V5 transitive dirty closure differs")
    return dirty
def warm_v5_original_mapping(original:dict,dirty_outputs:list[dict])->dict:
    changed={}
    for row in dirty_outputs:
        p=PurePosixPath(row["path"]);name="target-upper/"+str(p)
        require(not p.is_absolute() and ".." not in p.parts and
                (p.parts[:2]==("release","build") or str(p)=="release/mysync")
                and name not in changed and HEX.fullmatch(row["sha256"]) is not None,
                "V5 original dirty output path differs")
        changed[name]=row["sha256"]
    require(len(dirty_outputs)==len(changed)==15 and "target-upper/release/mysync" in changed
        and set(original)==POSTLINK_V5_RESULTS|{"../guardian.sha256"}|set(changed)
        and all(original[k]==v for k,v in changed.items()),"V5 original actual dirty output seal differs")
    # The raw executable is packaged; other original changed artifacts are
    # independently hashed in the producer receipt, not copied into a package.
    return {("producer-plan/guardian.sha256" if k=="../guardian.sha256" else "@raw" if k=="target-upper/release/mysync" else k):v
            for k,v in original.items() if k not in changed or k=="target-upper/release/mysync"}

def warm_v4_original_mapping(original:dict)->dict:
    require(set(original)==POSTLINK_V4_RESULTS|{"../guardian.sha256","target-upper/release/mysync"},
            "V4 original successful guardian paths differ")
    return {("producer-plan/guardian.sha256" if k=="../guardian.sha256" else "@raw" if k=="target-upper/release/mysync" else k):v
            for k,v in original.items()}

def verify_postlink_v4_current(root:Path,entries:dict,receipt:dict,release:dict,raw:Path,host:Path,row:dict,*,v5:bool=False)->None:
    import shlex
    original_rows=postlink_manifest_rows(root/"producer-actual.sha256")
    original=(warm_v5_original_mapping(original_rows,json.loads((root/"raw-release.json").read_text())["dirty_outputs"])
              if v5 else warm_v4_original_mapping(original_rows))
    require(all(v==(sha(raw) if k=="@raw" else entries[k]) for k,v in original.items()),"V4 actual original receipt bytes differ")
    plan=postlink_manifest_rows(root/"producer-plan/guardian.sha256")
    require(set(plan)==(POSTLINK_V5_PLAN if v5 else POSTLINK_V4_PLAN) and all(plan[k]==entries["producer-plan/"+k] for k in plan),"V4 exact guardian plan differs")
    pins=postlink_manifest_rows(root/"producer-plan/prior-pins.sha256")
    prior=[v for k,v in pins.items() if PurePosixPath(k).is_absolute() and k.endswith("/actual-build-centeral-release/normal-release-artifacts.jsonl" if v5 else "/results/normal-release-artifacts.jsonl")]
    require(prior==[entries["prior-producer-artifacts.jsonl"]],"V4 exact old real Cargo donor differs")
    if v5:
        prior_guard=postlink_manifest_rows(root/"prior-producer-plan.sha256")
        prior_actual=postlink_manifest_rows(root/"prior-producer-actual.sha256")
        require(entries["producer-plan/prior-artifacts.jsonl"]==entries["prior-producer-artifacts.jsonl"]
            and [v for k,v in pins.items() if PurePosixPath(k).is_absolute() and k.endswith("/production-provider-release-guard-v2-held/guardian.sha256")]==[entries["prior-producer-plan.sha256"]]
            and [v for k,v in pins.items() if PurePosixPath(k).is_absolute() and k.endswith("/production-provider-release-guard-v2-held/actual-build-centeral-release/strict.sha256")]==[entries["prior-producer-actual.sha256"]]
            and prior_actual.get("../guardian.sha256")==entries["prior-producer-plan.sha256"]
            and prior_actual.get("normal-release-artifacts.jsonl")==entries["prior-producer-artifacts.jsonl"]
            and prior_guard.get("retained-artifacts.json")==entries["prior-producer-retained.json"],
            "V5 exact prior release guardian/actual/Fresh artifact provenance differs")
        require((root/"namespace-terminal").read_text().strip()=="0"
            and entries["archive-expanded-actual.txt"]==entries["producer-plan/archive-expanded.txt"],
            "V5 single owned namespace/archive proof differs")
    # Native host probe is sealed by the actual ordinary strip plan's prior
    # input manifest; never accept a same-name probe from another target.
    strip_actual=postlink_manifest_rows(root/"strip-actual.sha256")
    strip_plan=postlink_manifest_rows(root/"strip-plan/strict.sha256")
    strip_pins=postlink_manifest_rows(root/"strip-plan/prior-pins.sha256")
    require(strip_actual.get("../strict.sha256")==entries["strip-plan/strict.sha256"]
        and strip_plan.get("prior-pins.sha256")==entries["strip-plan/prior-pins.sha256"]
        and strip_actual.get("output/strip-proof.json")==receipt["post_link_strip_proof_sha256"]
        and strip_actual.get("output/artifacts/mysync")==release["final_sha256"],
        "V4 actual normal strip plan/outcome differs")
    host_pins=[v for k,v in strip_pins.items() if PurePosixPath(k).is_absolute() and k.endswith("/target-upper/.rustc_info.json")]
    require(host_pins==[sha(host)],"V4 native host input not retained by strip plan")
    postlink_v2_source_identity(root/"producer-plan/tracked-tree",root/"source-commit-object",receipt)
    tracked=(root/"producer-plan/tracked-tree").read_bytes().count(b"\0")
    actual=json.loads((root/"raw-release.json").read_text())
    require(actual["source_commit"]==receipt["source_commit"] and actual["source_tree"]==receipt["source_tree"]
        and actual["sha256"]==sha(raw) and actual["bytes"]==raw.stat().st_size
        and actual["test_hook_markers_absent"] is True and (root/"child-terminal").read_text().strip()=="0",
        "V4 actual ordinary raw source/output differs")
    outer=json.loads((root/"outer-result.json").read_text())
    empty={"LoadState":"not-found","ActiveState":"inactive","InvocationID":"","ControlGroup":""}
    before=json.loads((root/"child-before.json").read_text());after=json.loads((root/"child-after.json").read_text())
    require(outer.get("transport_status")==0 and outer.get("guard_stop") is None and outer.get("resource_status")=="pass"
        and outer.get("retire0")==outer.get("retire1")==empty
        and outer.get("retire_fs_absent0") is True and outer.get("retire_fs_absent1") is True
        and json.loads((root/"guardian-ack.json").read_text())==json.loads((root/"child-identity.json").read_text())
        and all(before[k]==after[k] for k in ("pid","unit","cgroup","process_cgroup","cpu_affinity","no_new_privs","memory_max","memory_swap_max","cpu_max","memory_events"))
        and after["memory_max"]==6442450944 and after["memory_swap_max"]==0 and after["cpu_max"]=="100000 100000"
        and after["cpu_affinity"]=="8" and after["no_new_privs"]=="1" and 0<after["memory_peak"]<=after["memory_max"]
        and after["swap_current"]==after["swap_peak"]==0 and all(x==0 for x in after["memory_events"].values()),
        "V4 actual ownership/resource/retirement proof differs")
    commands=json.loads((root/"producer-plan/root-commands.json").read_text())
    require(set(commands)==(V5_DIRTY if v5 else {"centeral_sdk","centeral","mysync"}) and actual["root_commands"]==commands,
        "V4 actual normal SDK/root command identity differs")
    wrapper=[json.loads(l) for l in (root/"rustc-wrapper.jsonl").read_text().splitlines()]
    compiled=[x for x in wrapper if x["kind"]=="normal-root"]
    require(len(compiled)==len(commands) and {x["crate"] for x in compiled}==set(commands) and all(x["argv"]==commands[x["crate"]] for x in compiled)
        and len(wrapper)==len(commands)+3 and all(x["kind"] in ("normal-root","metadata-version","metadata-target") for x in wrapper),
        "V4 actual wrapper command inventory differs")
    logs=[shlex.split(l.split(chr(96),2)[1]) for l in (root/"normal-release.stderr").read_text().splitlines()
          if "Running "+chr(96) in l and "/toolchain/bin/rustc " in l]
    require(len(logs)==len(commands) and {tuple(x) for x in logs}=={tuple(["/proof/normal-wrapper.py"]+x) for x in commands.values()},
        "V4 actual verbose compiler commands differ")
    for name,command in commands.items():
        require(json.loads((root/("rustc-root-"+name+".json")).read_text())=={"crate":name,"argv":command}
            and "--test" not in command and "opt-level=3" in command
            and (("codegen-units=1" in command and "strip=symbols" in command and "linker-plugin-lto" in command) if name=="centeral_sdk" or (v5 and name not in {"centeral","mysync"})
                 else ("codegen-units=8" in command and "strip=debuginfo" in command)),
            "V4 actual normal effective SDK/root profile differs")
    flags={n:["-C "+c[i+1] for i in range(len(c)-1) if c[i]=="-C" and re.fullmatch(r"(?:opt-level=\S+|codegen-units=\S+|(?:linker-plugin-)?lto(?:=\S+)?|strip=\S+|link-arg=-Wl,-z,pack-relative-relocs)",c[i+1])] for n,c in commands.items()}
    require(flags==release["root_rustc_flags"],"V4 actual SDK/root flags differ")
    def load_artifacts(path):
        rr=[json.loads(l) for l in path.read_text().splitlines() if l.startswith("{")]
        require([x.get("success") for x in rr if x.get("reason")=="build-finished"]==[True],"V4 actual Cargo completion differs")
        result={}
        for x in (r for r in rr if r.get("reason")=="compiler-artifact"):
            k=json.dumps([x["package_id"],x["target"]["name"],x["target"]["kind"],x["profile"],sorted(x["features"])],sort_keys=True)
            require(k not in result and x["filenames"] and len(x["filenames"])==len(set(x["filenames"])),"V4 Cargo artifact identity duplicate")
            result[k]=x
        return result
    new=load_artifacts(root/"normal-release-artifacts.jsonl");old=load_artifacts(root/"prior-producer-artifacts.jsonl")
    if v5:
        dirty=declared_v5_dirty(json.loads((root/"producer-plan/dirty-closure.json").read_text()),list(old.values()))
        roots=[x for x in new.values() if x["target"]["name"] in dirty]
        require(all(x["package_id"].startswith("path+file:///work/centeral") and x["profile"]["test"] is False
            and x["profile"]["opt_level"]=="3" and not x["profile"]["debug_assertions"] for x in roots),
            "V5 fresh dirty root profile/source differs")
    else:
        roots=[x for x in new.values() if (x["package_id"]=="path+file:///work/centeral#0.1.0" and x["target"]["name"] in ("centeral","mysync"))
            or (x["package_id"]=="path+file:///work/centeral/crates/centeral-sdk#0.1.0" and x["target"]["name"]=="centeral_sdk")]
    fresh=sum(x["fresh"] is True for x in new.values())
    require(new.keys()==old.keys() and len(roots)==len(commands) and {x["target"]["name"] for x in roots}==set(commands)
        and row in roots and row["target"]["name"]=="mysync" and row["fresh"] is False
        and sorted(row["features"])==receipt["selected_features"] and row["profile"]["test"] is False
        and row["profile"]["opt_level"]=="3" and fresh==len(new)-len(roots)
        and actual["actual_artifacts"]==len(new) and actual["actual_dependency_fresh"]==fresh
        and actual["root_nonfresh"]==len(roots) and release["cached_dependency_artifacts"]==fresh,
        "V4 actual normal warm graph/SDK-root count differs")
    for k,x in new.items():
        require(x["filenames"]==old[k]["filenames"] and x.get("executable")==old[k].get("executable") and x["fresh"] is (x not in roots),
            "V4 actual normal dependency/source rebuilt paths differ")
    retained=json.loads((root/"producer-plan/retained-artifacts.json").read_text())
    expected={f.removeprefix("/build/") for x in old.values() for f in x["filenames"]}
    replaced={f.removeprefix("/build/") for x in roots for f in x["filenames"]}
    require(len(retained)==len(expected) and {x["path"] for x in retained}==expected and replaced<=expected
        and all(HEX.fullmatch(x["sha256"]) is not None for x in retained)
        and (root/"mounted-before.log").read_text().strip()==f"EXACT_MOUNTED_CURRENT_NORMAL_{tracked}_RETAINED_{len(expected)}"
        and (root/"mounted-after.log").read_text().strip()==f"EXACT_MOUNTED_CURRENT_NORMAL_{tracked}_RETAINED_{len(expected)-len(replaced)}",
        "V4 actual immutable warm output closure differs")
    if v5:
        old_retained=json.loads((root/"prior-producer-retained.json").read_text())
        old_by_path={x["path"]:x for x in old_retained}
        names={f.removeprefix("/build/"):x["target"]["name"] for x in new.values() for f in x["filenames"]}
        require(len(old_retained)==len(old_by_path)==len(expected) and set(old_by_path)==expected
            and all(x["root"] is (x["path"] in replaced) and x["name"]==names[x["path"]] and
                    (x["path"] in replaced or all(x[k]==old_by_path[x["path"]][k] for k in ("size","mode","sha256")))
                    for x in retained),"V5 exact genuine prior Fresh artifact file identity differs")
        outputs=actual["dirty_outputs"];by_path={x["path"]:x for x in outputs}
        require(len(outputs)==len(by_path)==len(replaced) and set(by_path)==replaced
            and all(x["fresh"] is False and x["name"]==names[x["path"]] and HEX.fullmatch(x["sha256"]) is not None
                    and isinstance(x["bytes"],int) and x["bytes"]>0 for x in outputs)
            and by_path["release/mysync"]=={"path":"release/mysync","name":"mysync","sha256":sha(raw),"bytes":raw.stat().st_size,"fresh":False},
            "V5 genuine fresh dirty upper output identity differs")
    require(entries["normal-metadata.json"]==receipt["metadata_sha256"] and entries["graph.txt"]==entries["producer-plan/graph.txt"]==receipt["production_tree_sha256"]
        and entries["normal-release-artifacts.jsonl"]==receipt["release_artifacts_sha256"]
        and entries["raw-loader.txt"]==release["raw_loader_sha256"] and sha(host)==receipt["native_host_info_sha256"],
        "V4 actual source/graph/host/artifact receipt differs")


def postlink_inventory_schema(relative: set, release_format: str) -> str:
    if release_format=="mysync.normal-cgu8-final.v5":
        require(relative==POSTLINK_RAW_FILES_V5,"V5 actual raw path inventory differs")
        return "v5"
    if release_format=="mysync.normal-cgu8-final.v4":
        require(relative==POSTLINK_RAW_FILES_V4,"V4 actual raw path inventory differs")
        return "v4"
    if release_format=="mysync.normal-cgu8-final.v3":
        require(relative==POSTLINK_RAW_FILES_V3,"V3 raw paths/release schema differ")
        return "v3"
    require(release_format=="mysync.normal-cgu8-final.v1","Raw compiler release schema differs")
    require(relative in (POSTLINK_RAW_FILES,POSTLINK_RAW_FILES_V2),"Raw compiler manifest paths differ")
    return "v2" if relative==POSTLINK_RAW_FILES_V2 else "v1"


def verify_postlink_provenance(raw: Path, manifest: Path, release: dict, receipt: dict, row: dict,
                               native_host_info: Path | None) -> None:
    """Bind actual raw compiler manifest without rewriting producer paths."""
    require(native_host_info is not None and row.get("fresh") is False,
            "Post-link requires actual host-native noncached Cargo executable")
    check(manifest,receipt["post_link_raw_manifest_sha256"])
    require(release.get("raw_manifest_sha256")==receipt["post_link_raw_manifest_sha256"],
            "Final receipt raw manifest differs")
    entries=postlink_manifest_rows(manifest)
    relative={name for name in entries if not PurePosixPath(name).is_absolute()}
    absolute=set(entries)-relative
    schema=postlink_inventory_schema(relative,release.get("format"))
    v2=schema=="v2"
    v3=schema=="v3"
    v4=schema=="v4"
    v5=schema=="v5"
    if v3 or v4 or v5:
        require(len(absolute)==2 and release.get("format")=="mysync.normal-cgu8-final."+schema,"Warm raw paths/release schema differ")
        for name in relative:check(relative_pin(manifest.parent,name),entries[name])
        rp=[PurePosixPath(n) for n in absolute if PurePosixPath(n).name=="mysync"]
        hp=[PurePosixPath(n) for n in absolute if PurePosixPath(n).name==".rustc_info.json"]
        require(len(rp)==len(hp)==1 and ".." not in rp[0].parts and ".." not in hp[0].parts
            and rp[0].parent.name=="release" and rp[0].parent.parent==hp[0].parent and raw.parent.parent==native_host_info.parent,
            "V3 raw target path differs")
        check(raw,entries[str(rp[0])]);check(native_host_info,entries[str(hp[0])])
        require(entries[str(rp[0])]==release.get("raw_sha256") and entries[str(hp[0])]==receipt["native_host_info_sha256"],"V3 raw/host identity differs")
        if v4 or v5:verify_postlink_v4_current(manifest.parent,entries,receipt,release,raw,native_host_info,row,v5=v5)
        else:verify_postlink_v3_warm(manifest.parent,entries,receipt,release,raw,native_host_info,row)
        return
    require((relative==POSTLINK_RAW_FILES or v2) and len(absolute)==2,"Raw compiler manifest paths differ")
    for name in relative:
        check(relative_pin(manifest.parent,name),entries[name])
    # Original manifest records physical producer host paths. Map only the
    # exact two suffixes from the one same target, then hash actual private
    # mounted Cargo raw executable and its actual host probe; never substitute
    # final bytes or rewrite the original manifest.
    producer_raw=[PurePosixPath(n) for n in absolute if PurePosixPath(n).name=="mysync"]
    producer_host=[PurePosixPath(n) for n in absolute if PurePosixPath(n).name==".rustc_info.json"]
    require(len(producer_raw)==len(producer_host)==1,"Ambiguous raw producer paths")
    rp,hp=producer_raw[0],producer_host[0]
    require(str(rp) in entries and str(hp) in entries and ".." not in rp.parts and ".." not in hp.parts
            and rp.parent.name=="release" and rp.parent.parent==hp.parent
            and raw.parent.parent==native_host_info.parent,"Raw producer target provenance differs")
    check(raw,entries[str(rp)]);check(native_host_info,entries[str(hp)])
    require(entries[str(rp)]==release.get("raw_sha256") and entries[str(hp)]==receipt["native_host_info_sha256"]
            and entries["normal-metadata.json"]==receipt["metadata_sha256"]
            and entries["normal-feature-tree.txt"]==receipt["production_tree_sha256"]
            and entries["normal-release-artifacts.jsonl"]==receipt["release_artifacts_sha256"],
            "Actual raw manifest graph/artifact digest differs")
    if v2:
        verify_postlink_v2_original(manifest.parent,entries,receipt,raw,native_host_info)
    else:
        require((manifest.parent/"terminal").read_text().strip()=="1"
                and entries["source-before"]==entries["source-after-final"]
                and (manifest.parent/"source-before").read_text().startswith("exact source "+receipt["source_commit"]+": "),
                "Original raw terminal/source verification differs")
    actual=json.loads((manifest.parent/"raw-actual-release.json").read_text())
    require(actual.get("format")==("mysync.normal-cgu8-raw.v2" if v2 else "mysync.normal-cgu8-raw.v1")
            and actual.get("source_commit")==receipt["source_commit"] and actual.get("source_tree")==receipt["source_tree"]
            and actual.get("raw_executable")==row["executable"] and actual.get("raw_sha256")==release.get("raw_sha256")
            and actual.get("raw_bytes")==release.get("raw_bytes") and actual.get("raw_build_id")==release.get("final_build_id")
            and actual.get("cargo_success") is True and actual.get("cargo_fresh") is False
            and actual.get("normal_wrapper_terminal")==1 and actual.get("raw_symtab_present") is True
            and actual.get("raw_dynsym_present") is True and actual.get("actual_features")==receipt.get("selected_features")
            and actual.get("host_info_sha256")==receipt["native_host_info_sha256"]
            and actual.get("profile_override")==release.get("profile_override")
            and actual.get("root_rustc_flags")==release.get("root_rustc_flags")
            and actual.get("cached_dependency_artifacts")==release.get("cached_dependency_artifacts")
            and actual.get("raw_loader_sha256")==entries["raw-loader.txt"],
            "Actual raw receipt source/profile/artifact differs")
    commands={}
    for line in (manifest.parent/"normal-release.stderr").read_text().splitlines():
        match=re.search(r"Running `/toolchain/bin/rustc --crate-name (centeral|mysync) ",line)
        if match:
            name=match.group(1);require(name not in commands,"Duplicate actual root rustc command")
            commands[name]=re.findall(r"-C (?:opt-level=\S+|codegen-units=\S+|(?:linker-plugin-)?lto(?:=\S+)?|strip=\S+|link-arg=-Wl,-z,pack-relative-relocs)",line)
    require(set(commands)=={"centeral","mysync"} and commands==actual.get("root_rustc_flags"),
            "Actual verbose root profile commands differ")
    records=[]
    for line in (manifest.parent/"normal-release-artifacts.jsonl").read_text().splitlines():
        if line.startswith("{"):
            records.append(json.loads(line))
    finished=[r.get("success") for r in records if r.get("reason")=="build-finished"]
    selected=[r for r in records if r.get("reason")=="compiler-artifact" and r.get("target",{}).get("name")=="mysync" and r.get("executable")]
    require(finished==[True] and selected==[row] and row.get("fresh") is False
            and sorted(row.get("features",[]))==receipt.get("selected_features")
            and row["profile"]["test"] is False and row["profile"]["opt_level"]=="3",
            "Actual raw Cargo success/selected row differs")


def verify_postlink_strip(raw: Path, final: Path, proof: dict, release: dict, receipt: dict, row: dict) -> None:
    """Verify explicit ordinary strip of owned copy; never substitute final for Cargo raw."""
    truth={"program_headers_exact","normalized_elf_header_exact","dynamic_table_exact","dynamic_symbols_exact",
           "version_requirements_exact","notes_exact","loader_dependencies_exact","final_symtab_absent",
           "final_strtab_absent","final_debug_absent","final_dynsym_present","relr_exact"}
    exact_keys(proof,truth|{"format","raw_sha256","raw_bytes","final_sha256","final_bytes","build_id",
                           "loadable_segments_exact","strip_tool_sha256","strip_command"},"post-link strip proof")
    require(proof["format"]=="mysync.normal-postlink-strip.v1" and all(proof[k] is True for k in truth),
            "Incomplete actual strip proof")
    require(proof["strip_command"]==["/usr/bin/strip","--strip-all","owned-copy-only"]
            and proof["strip_tool_sha256"]==sha(Path("/usr/bin/strip")), "Actual ordinary strip tool differs")
    require(raw != final and (raw.stat().st_dev,raw.stat().st_ino)!=(final.stat().st_dev,final.stat().st_ino)
            and proof["raw_sha256"]==sha(raw) and proof["final_sha256"]==sha(final)
            and proof["raw_bytes"]==raw.stat().st_size and proof["final_bytes"]==final.stat().st_size
            and proof["raw_sha256"]!=proof["final_sha256"] and proof["raw_bytes"]>proof["final_bytes"]>64
            and receipt["binaries"]["mysync"]=={"sha256":proof["final_sha256"],"bytes":proof["final_bytes"]},
            "Raw/final distinct actual artifact binding differs")
    require(release.get("format") in ("mysync.normal-cgu8-final.v1","mysync.normal-cgu8-final.v3","mysync.normal-cgu8-final.v4","mysync.normal-cgu8-final.v5")
            and release.get("source_commit")==receipt["source_commit"] and release.get("source_tree")==receipt["source_tree"]
            and release.get("raw_executable")==row["executable"] and release.get("raw_sha256")==proof["raw_sha256"]
            and release.get("raw_bytes")==proof["raw_bytes"] and release.get("final_sha256")==proof["final_sha256"]
            and release.get("final_bytes")==proof["final_bytes"] and release.get("final_build_id")==proof["build_id"]
            and release.get("final_strip_proof_sha256")==receipt["post_link_strip_proof_sha256"]
            and release.get("host_info_sha256")==receipt.get("native_host_info_sha256")
            and release.get("features")==receipt.get("selected_features")
            and release.get("actual_cargo_success") is True and release.get("cargo_fresh") is False
            and release.get("original_wrapper_terminal")== (0 if release.get("format") in ("mysync.normal-cgu8-final.v3","mysync.normal-cgu8-final.v4","mysync.normal-cgu8-final.v5") else 1) and release.get("final_symbols_stripped") is True
            and release.get("runtime_loadable_bytes_equal") is True
            and isinstance(release.get("raw_manifest_sha256"),str) and HEX.fullmatch(release["raw_manifest_sha256"]) is not None,
            "Actual final profile/source/Cargo receipt differs")
    flags=release.get("root_rustc_flags")
    require(release.get("profile_override")=="profile.release.package.centeral.codegen-units=8"
            and isinstance(flags,dict) and set(flags)==(V5_DIRTY if release.get("format")=="mysync.normal-cgu8-final.v5" else {"centeral_sdk","centeral","mysync"} if release.get("format")=="mysync.normal-cgu8-final.v4" else {"centeral","mysync"})
            and all(isinstance(v,list) and all(isinstance(flag,str) for flag in v) and
                ({"-C opt-level=3","-C codegen-units=1","-C strip=symbols","-C linker-plugin-lto"} if n=="centeral_sdk" or (release.get("format")=="mysync.normal-cgu8-final.v5" and n not in {"centeral","mysync"})
                 else {"-C opt-level=3","-C codegen-units=8","-C strip=debuginfo"})<=set(v) for n,v in flags.items())
            and "-C linker-plugin-lto" in flags["centeral"]
            and {"-C lto=thin","-C link-arg=-Wl,-z,pack-relative-relocs"}<=set(flags["mysync"]),
            "Actual root profile override/flags differ")
    ri=postlink_load_identity(raw);fi=postlink_load_identity(final)
    require(ri==fi and ri[2]==proof["loadable_segments_exact"],"Post-link runtime load bytes or program headers changed")
    def elf_read(path: Path, *flags: str) -> str:
        return subprocess.run(["readelf",*flags,str(path)],check=True,capture_output=True,text=True).stdout
    raw_sections=elf_read(raw,"-SW");final_sections=elf_read(final,"-SW")
    require(re.search(r"\s\.symtab\s",raw_sections) is not None
            and re.search(r"\s\.(?:symtab|strtab|debug_[^\s]+)\s",final_sections) is None
            and re.search(r"\s\.dynsym\s",final_sections) is not None,
            "Ordinary final symbol/debug stripping differs")
    for args in (("-dW",),("--dyn-syms","-W"),("-nW",),("-VW",)):
        require(elf_read(raw,*args)==elf_read(final,*args),"Post-link dynamic/version/note identity differs")
    notes=elf_read(final,"-nW")
    require(re.findall(r"Build ID: ([0-9a-f]+)",notes)==[proof["build_id"]],"Post-link build ID differs")
    dynamic=elf_read(final,"-dW")
    require(all(f"({tag})" in dynamic for tag in ("RELR","RELRSZ","RELRENT"))
            and not re.search(r"NEEDED.*libQt6",dynamic)
            and "GLIBC_ABI_DT_RELR" in elf_read(final,"-VW"),"Post-link native loader contract differs")


def verify_unified_release_executable(row: dict, receipt: dict, native_host_info: Path | None,
                                      postlink: tuple[dict,dict,Path] | None = None, final: Path | None = None) -> Path:
    """Bind explicit target or actual host-native Cargo release artifact."""
    profile = row["profile"]
    require(profile["opt_level"] == "3" and profile["debug_assertions"] is False
            and profile["test"] is False, "Dispatcher is not normal optimized release")
    executable = physical(Path(row["executable"]))
    require((postlink is None)==(final is None), "Incomplete post-link raw/final evidence")
    expected = receipt["binaries"]["mysync"]["sha256"] if postlink is None else postlink[0]["raw_sha256"]
    require(executable.name == "mysync" and executable.parent.name == "release"
            and str(executable) in row["filenames"] and sha(executable)==expected,
            "Dispatcher identity differs from Cargo production artifact")
    host_digest = receipt.get("native_host_info_sha256")
    require((host_digest is not None) == (native_host_info is not None),
            "Incomplete host-native Cargo target evidence")
    if native_host_info is None:
        require(executable.parent.parent.name == TARGET,
                "Explicit Cargo target directory differs from package target")
    else:
        # Cargo's actual host probe cache is part of the same target tree.
        # Never infer the host from a relocated ELF or rewrite Cargo's JSON.
        require(executable.parent.parent.name != TARGET
                and native_host_info == executable.parent.parent / ".rustc_info.json",
                "Host-native Cargo evidence must belong to this release target directory")
        info = json.loads(check(native_host_info, host_digest).read_text())
        require(isinstance(info, dict) and isinstance(info.get("outputs"), dict)
                and type(info.get("rustc_fingerprint")) is int, "Invalid Cargo host probe cache")
        hosts = []
        for record in info["outputs"].values():
            require(isinstance(record, dict), "Invalid Cargo host probe result")
            if record.get("success") is not True or record.get("code") != 0:
                continue
            stdout = record.get("stdout")
            if not isinstance(stdout, str) or not stdout.startswith("rustc "):
                continue
            matches = re.findall(r"^host: ([^\s]+)$", stdout, re.MULTILINE)
            require(len(matches) == 1, "Ambiguous Cargo compiler host probe")
            hosts.extend(matches)
        require(hosts == [TARGET], "Cargo host does not match package target")
    elf_role(executable, library=False)
    if postlink is not None:
        require(final is not None,"Missing final owned artifact")
        verify_postlink_provenance(executable,postlink[2],postlink[1],receipt,row,native_host_info)
        verify_postlink_strip(executable,final,postlink[0],postlink[1],receipt,row)
    return executable


def runtime_recipe_licenses(selected: list[dict]) -> str:
    # First-party MIT plus exact selected declared expressions. A crate with
    # no SPDX expression must already have a collected notice; identify that
    # notice without claiming an unverified grant. Never inherit historical
    # GPL metadata merely because a different companion was once packaged.
    expressions = {"MIT", "Apache-2.0"}
    for package in selected:
        expression = package.get("license")
        if not expression:
            label = re.sub(r"[^A-Za-z0-9.-]", "-", package["name"])
            expression = "LicenseRef-Notice-" + label
        require(isinstance(expression, str) and 0 < len(expression) <= 256
                and re.fullmatch(r"[A-Za-z0-9.+() /_-]+", expression) is not None,
                "Unexpected selected package license expression")
        expressions.add(expression)
    return " ".join("'" + value + "'" for value in sorted(expressions))


def verify_provider_api_proof(proof: dict, receipt: dict) -> None:
    # Separate owned actual runtime evidence; no daemon/app execution during packaging.
    common={"format", "source_commit", "source_tree", "dispatcher_sha256",
            "client_sha256", "client_soname", "checks"}
    is_specialized=proof.get("format")=="mysync.native-provider-api-proof.v2"
    if is_specialized:
        exact_keys(proof, common|{"selected_features","client_header_sha256","client_exports","modes"}|
                   ({"canonical_routes"} if "canonical_routes" in proof else set()) |
                   ({"vault_checks"} if "vault_checks" in proof else set()),"provider API qualification")
    else:
        exact_keys(proof,common|{"capability"},"provider API qualification")
    require(proof["format"] in {"mysync.native-provider-api-proof.v1","mysync.native-provider-api-proof.v2"}
            and proof["source_commit"]==receipt["source_commit"] and proof["source_tree"]==receipt["source_tree"]
            and proof["dispatcher_sha256"]==receipt["binaries"]["mysync"]["sha256"],
            "Provider API proof is not bound to this exact source and executable")
    require(isinstance(proof["client_sha256"],str) and HEX.fullmatch(proof["client_sha256"]) is not None
            and proof["client_soname"]=="libmysync.so.1", "Provider API proof has incompatible client or SONAME")
    features=unified_features(receipt.get("selected_features"))
    checks=set(COMMON_RUNTIME_CHECKS)
    if is_specialized:
        require(proof["selected_features"]==sorted(features),"Provider API proof belongs to a different compiled feature graph")
        require(isinstance(proof["client_header_sha256"],str) and HEX.fullmatch(proof["client_header_sha256"]) is not None,
                "Invalid qualified client header identity")
        exports=proof["client_exports"]
        require(isinstance(exports,list) and all(isinstance(e,str) and re.fullmatch(r"[a-z0-9_]+",e) is not None for e in exports)
                and exports==sorted(set(exports)),"Invalid actual ABI export list")
        require(CLIENT_ABI_EXPORTS <= set(exports),"Actual ABI base export missing")
        if "vault_checks" in proof:
            require(vault_qualified(proof),"Original vault provider/client runtime proof incomplete")

        modes=proof["modes"]
        require(isinstance(modes,dict) and modes.keys()<=MODE_POLICY.keys(),"Unknown specialized capability proof")
        for mode,evidence in modes.items():
            policy=MODE_POLICY[mode]
            require(policy["feature"] in features and policy["exports"]<=set(exports),"Uncompiled specialized feature or missing actual ABI export")
            require(policy.get("requires_modes",set()) <= modes.keys(),"Specialized mode lacks its qualified base capability")
            exact_keys(evidence,policy["checks"],"specialized actual runtime checks")
            require(all(value is True for value in evidence.values()),"Specialized actual provider/client proof incomplete")
        routes=proof.get("canonical_routes",{})
        require(isinstance(routes,dict) and routes.keys()<=CANONICAL_ROUTE_CHECKS.keys(),"Unknown canonical route proof")
        for route,evidence in routes.items():
            exact_keys(evidence,CANONICAL_ROUTE_CHECKS[route],"canonical actual runtime checks")
            require(all(value is True for value in evidence.values()),"Canonical route qualification incomplete")
        checks|={"actual_owned_listener_startup","single_runtime_executable"}
    else:
        require(proof["capability"]==PROVIDER_CAPABILITY and features==UNIFIED_FEATURES,
                "Ordinary proof cannot qualify a specialized graph")
    exact_keys(proof["checks"],checks,"provider API runtime checks")
    require(all(value is True for value in proof["checks"].values()),"Provider API runtime proof incomplete")



CLIENT_ABI_EXPORTS = frozenset({
    "abi_version", "cancel_new", "cancel_request", "cancel_free", "client_open",
    "client_free", "keyboard_offer", "roster", "roster_len", "roster_id", "roster_free",
    "resource_register", "resource_get", "resource_put", "resource_delete", "resource_seal",
    "resource_open", "buffer_data", "buffer_len", "buffer_free",
})


def verify_provider_client_library(path: Path, proof: dict) -> None:
    # The client package independently owns the DSO. Read-only verification
    # binds the assembled provider to its actual qualified client bytes.
    check(path, proof["client_sha256"])
    dynamic = subprocess.run(["readelf", "-dW", str(path)], check=True,
                             capture_output=True, text=True).stdout
    sonames = re.findall(r"Library soname: \[([^\]]+)\]", dynamic)
    require(sonames == [proof["client_soname"]] == ["libmysync.so.1"],
            "Actual client library SONAME differs from provider proof")
    symbols = subprocess.run(["readelf", "--dyn-syms", "--wide", str(path)],
                             check=True, capture_output=True, text=True).stdout
    exports = {row.split()[-1].removeprefix("mysync_v1_").removesuffix("@@MYSYNC_1")
               for row in symbols.splitlines() if " GLOBAL " in row and " DEFAULT " in row
               and " UND " not in row and row.split()[-1].startswith("mysync_v1_")
               and row.split()[-1].endswith("@@MYSYNC_1")}
    expected = set(proof.get("client_exports", CLIENT_ABI_EXPORTS))
    require(exports == expected and CLIENT_ABI_EXPORTS <= exports,
            "Actual client library export set differs from exact qualified ABI")
    for mode in qualified_modes(proof):
        require(MODE_POLICY[mode]["exports"]<=exports,"Actual specialized client ABI export missing")


# At least the known affected consumers must participate. The coordinator can
# add newly discovered deployed consumers, never silently omit a known client.
KNOWN_CONSUMERS = frozenset({"myfm", "mykb", "mypass", "control", "wikidict", "mymail"})


def verify_consumer_readiness(readiness: dict, proof: dict, artifact_root: Path) -> tuple[set[str], set[str]]:
    common={"format", "source_commit", "source_tree", "dispatcher_sha256", "client_sha256", "consumers"}
    partial=readiness.get("format")=="mysync.native-consumer-readiness.v2"
    exact_keys(readiness,common|({"deferred"} if partial else set()),"consumer readiness")
    require(readiness["format"] in {"mysync.native-consumer-readiness.v1","mysync.native-consumer-readiness.v2"}
            and all(readiness[name]==proof[name] for name in ("source_commit","source_tree","dispatcher_sha256","client_sha256")),
            "Consumer readiness belongs to a different provider/client generation")
    consumers=readiness["consumers"]
    deferred=readiness.get("deferred",{})
    require(isinstance(consumers,dict) and bool(consumers) and isinstance(deferred,dict)
            and not consumers.keys()&deferred.keys() and KNOWN_CONSUMERS<=consumers.keys()|deferred.keys(),
            "Consumer readiness silently omits or double-counts an affected application")
    require(all(name in KNOWN_CONSUMERS and isinstance(reason,str) and 1<=len(reason)<=240
                and all(ord(c)>=32 for c in reason) for name,reason in deferred.items()),
            "Invalid explicitly deferred consumer reason")
    if "mypass" in consumers:
        require(vault_qualified(proof),"MyPass consumer requires actual original vault ABI proof")
    root = directory(artifact_root)
    used_paths = set()
    for name, record in consumers.items():
        require(isinstance(name, str) and re.fullmatch(r"[a-z0-9.-]+", name) is not None,
                "Invalid consumer label")
        exact_keys(record, {"source_commit", "package_path", "package_sha256", "test_path",
                            "test_sha256", "checks"}, "consumer readiness record")
        require(isinstance(record["source_commit"], str)
                and GIT_ID.fullmatch(record["source_commit"]) is not None,
                "Invalid consumer source identity")
        for field in ("package", "test"):
            relative = record[field + "_path"]
            require(isinstance(relative, str) and relative not in used_paths,
                    "Duplicate or invalid consumer artifact")
            used_paths.add(relative)
            check(relative_pin(root, relative), record[field + "_sha256"])
        checks = {"direct_api", "retired_cli_absent", "actual_native_qualification", "coherent_transaction"}
        exact_keys(record["checks"], checks, "consumer readiness checks")
        require(all(value is True for value in record["checks"].values()),
                "Consumer transport or coordinated transaction is not qualified")
    return set(consumers),set(deferred)


def qualification_flags(receipt: dict, args) -> tuple[bool, bool]:
    # Optional runtime/consumer receipts are release/deployment evidence, not
    # prerequisites for an ordinary source build of the correct feature graph.
    provider_proof = "provider_api_proof_sha256" in receipt
    consumer_proof = "consumer_readiness_sha256" in receipt
    require(provider_proof == (args.provider_api_proof is not None) == (args.provider_client_library is not None)
            and consumer_proof == (args.consumer_readiness is not None) == (args.consumer_artifacts is not None)
            and (not consumer_proof or provider_proof), "Incomplete optional release qualification inputs")
    return provider_proof, consumer_proof


def externalize_local_notices(local_package: bool, payload: Path, notices: Path,
                              external: str | None, output: Path) -> str | None:
    if not local_package or not external:
        return None
    spec = importlib.util.spec_from_file_location("mysync_local_notice_store", POLICY_ROOT / "scripts/local_notice_store.py")
    store = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(store)
    return store.local_notice_export(payload, notices, Path(external),
                                     "smallthingz.centeral", disposable_roots=(output,))

def normalize_unified_payload_directories(payload: Path) -> None:
    # Local notice export retires the entire license subtree. Recreate the
    # public receipt directory BEFORE normalizing, even under umask 077.
    (payload / "usr/share/licenses" / PACKAGE).mkdir(parents=True, exist_ok=True)
    for path in [payload, *payload.rglob("*")]:
        if path.is_dir():
            path.chmod(0o755)


def assemble_unified(args, receipt: dict) -> None:
    required = {"format", "source_commit", "source_tree", "target", "pkgrel",
        "cargo_lock_sha256", "metadata_sha256", "selected_graph_sha256",
        "production_tree_sha256", "release_artifacts_sha256", "binaries",
        "unit_sha256", "wake_unit_sha256", "ui"}
    optional = {"provider_api_proof_sha256", "consumer_readiness_sha256",
                "packaging_source_commit", "packaging_source_tree", "selected_features", "native_host_info_sha256",
                "post_link_strip_proof_sha256", "post_link_final_receipt_sha256", "post_link_raw_manifest_sha256"}
    require(required <= receipt.keys() <= required | optional, "Unexpected unified input fields")
    require(receipt["format"] == UNIFIED_FORMAT and receipt["target"] == TARGET,
            "Expected unified native product")
    for name in ("source_commit", "source_tree", "packaging_source_commit", "packaging_source_tree"):
        if name in receipt:
            require(isinstance(receipt[name], str) and GIT_ID.fullmatch(receipt[name]) is not None,
                    "Invalid source identity")
    require(("packaging_source_commit" in receipt) == ("packaging_source_tree" in receipt)
            and (ROOT == POLICY_ROOT or "packaging_source_commit" in receipt),
            "Separate compiled source and packaging policy require both identities")
    require(type(receipt["pkgrel"]) is int and receipt["pkgrel"] >= 11
            and receipt["pkgrel"] <= 999999, "Unified release must advance the installed app package")
    require(args.retained_package_metadata is None and args.production_tree is not None
            and args.release_artifacts is not None, "Unified app output requires actual release graph")
    provider_proof, consumer_proof = qualification_flags(receipt, args)
    check(ROOT / "Cargo.lock", receipt["cargo_lock_sha256"])
    metadata = json.loads(check(args.metadata, receipt["metadata_sha256"]).read_text())
    selected, graph, binaries = selected_product_graph(metadata, directory(args.vendor),
        check(args.production_tree, receipt["production_tree_sha256"]).read_text(),
        check(args.release_artifacts, receipt["release_artifacts_sha256"]).read_text(),
        unified_features(receipt.get("selected_features")))
    require(graph == receipt["selected_graph_sha256"], "Selected graph differs from qualified receipt")
    exact_keys(receipt["binaries"], {"mysync", "libmysync-ui.so"}, "unified binary set")
    artifact_root = directory(args.artifacts)
    paths = {}
    for name, pin in receipt["binaries"].items():
        exact_keys(pin, {"sha256", "bytes"}, "qualified binary identity")
        path = check(artifact_root / name, pin["sha256"])
        require(type(pin["bytes"]) is int and path.stat().st_size == pin["bytes"] > 64,
                "Wrong binary size")
        elf_role(path, library=name.endswith(".so"))
        paths[name] = path
    postlink_present="post_link_strip_proof_sha256" in receipt
    require(postlink_present == ("post_link_final_receipt_sha256" in receipt)
            == ("post_link_raw_manifest_sha256" in receipt)
            == (args.post_link_strip_proof is not None) == (args.post_link_final_receipt is not None)
            == (args.post_link_raw_manifest is not None),
            "Incomplete post-link strip qualification inputs")
    postlink=None
    if postlink_present:
        postlink=(json.loads(check(args.post_link_strip_proof,receipt["post_link_strip_proof_sha256"]).read_text()),
                  json.loads(check(args.post_link_final_receipt,receipt["post_link_final_receipt_sha256"]).read_text()),
                  check(args.post_link_raw_manifest,receipt["post_link_raw_manifest_sha256"]))
    verify_unified_release_executable(binaries["mysync"], receipt, args.native_host_info,postlink,paths["mysync"] if postlink is not None else None)
    proof = None
    qualified_consumers=set()
    deferred_consumers=set(KNOWN_CONSUMERS)
    if provider_proof:
        proof = json.loads(check(args.provider_api_proof, receipt["provider_api_proof_sha256"]).read_text())
        verify_provider_api_proof(proof, receipt)
        verify_provider_client_library(args.provider_client_library, proof)
        if consumer_proof:
            readiness = json.loads(check(args.consumer_readiness, receipt["consumer_readiness_sha256"]).read_text())
            qualified_consumers,deferred_consumers=verify_consumer_readiness(readiness, proof, args.consumer_artifacts)
    ui = receipt["ui"]
    exact_keys(ui, {"commit", "tree", "notice_files"}, "shared UI identity")
    require(ui["notice_files"] == UI_GRANTS, "Exact selected shared UI grants required")
    ui_root = directory(args.ui_root)
    verify_ui_selection(ROOT / "desktop-native/shared-ui.pin", ui_root, ui)
    parent = directory(args.output.parent)
    require(args.output == parent / args.output.name and not args.output.exists()
            and not args.output.is_symlink(), "Choose new output directory")
    args.output.mkdir(mode=0o700)
    marker = args.output / "INCOMPLETE"
    marker.write_text("Unified package not completed; do not install.\n")
    payload = args.output / "payload"
    payload.mkdir(mode=0o755)
    collector = load_collector()
    safe_copy(collector, paths["mysync"], payload / "usr/bin/mysync",
              receipt["binaries"]["mysync"]["sha256"], 0o755, elf=True)
    safe_copy(collector, paths["libmysync-ui.so"], payload / "usr/lib/mysync/libmysync-ui.so",
              receipt["binaries"]["libmysync-ui.so"]["sha256"], 0o644, elf=True)
    for source, destination, pin, mode in SERVICE_PAYLOAD[:2]:
        safe_copy(collector, ROOT / source, payload / destination, receipt[pin], mode)
    collector.copy(SOURCE / "native-desktop.desktop", payload / "usr/share/applications/centeral.desktop")
    collector.copy(ROOT / "desktop-native/centeral-desktop.svg",
                   payload / "usr/share/icons/hicolor/scalable/apps/centeral.svg")
    notices = args.output / "notices"
    local_package = os.environ.get("MY_LOCAL_PACKAGE") == "1"
    collector.package_project_notices(notices, local_package=local_package)
    collector.package_selected_dependency_notices(selected, notices, content_addressed=True,
                                                  local_package=local_package)
    runtime_licenses = payload / "usr/share/licenses/smallthingz.centeral"
    relocate_notices(notices, runtime_licenses, content_addressed=True)
    desktop_licenses = runtime_licenses / "share/ui"
    for index, (relative, digest) in enumerate(sorted(ui["notice_files"].items())):
        safe_copy(collector, relative_pin(ui_root, relative),
                  desktop_licenses / f"{index:02d}-{Path(relative).name}", digest)
    external_notice_record = externalize_local_notices(local_package, payload, runtime_licenses,
                                                        os.environ.get("MY_LOCAL_NOTICE_DIR"), args.output)
    normalize_unified_payload_directories(payload)
    files = {path.relative_to(payload).as_posix(): {
            "sha256": sha(path), "bytes": path.stat().st_size, "mode": stat.S_IMODE(path.stat().st_mode)}
            for path in sorted(payload.rglob("*")) if path.is_file()}
    manifest = {**receipt, "format": receipt["format"].replace("-prebuilt.", "-payload."),
                "package": "smallthingz.centeral", "files": files,
                "qualification": {"provider_runtime": provider_proof, "consumer_transaction": consumer_proof and not deferred_consumers,
                                  "qualified_consumers":sorted(qualified_consumers),"deferred_consumers":sorted(deferred_consumers)},
                "provider_capabilities": provider_capabilities(proof),
                "qualified_canonical_routes":sorted(proof.get("canonical_routes",{})) if proof else [], "local_package": local_package}
    if external_notice_record is not None:
        manifest["external_notice_record"] = external_notice_record
    manifest_path = runtime_licenses / "payload-manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    manifest_path.chmod(0o644)
    archive = args.output / "mysync-native-prebuilt.tar.gz"
    make_payload_archive(payload, archive)
    recipe = physical(SOURCE / "native-unified.PKGBUILD.in").read_text()
    require(recipe.count("@PAYLOAD_SHA256@") == recipe.count("@PKGREL@")
            == recipe.count("@RUNTIME_LICENSES@") == recipe.count("@PROVIDER_CAPABILITIES@") == 1, "Invalid unified app recipe")
    (args.output / "PKGBUILD").write_text(recipe.replace("@PAYLOAD_SHA256@", sha(archive))
                                          .replace("@PKGREL@", str(receipt["pkgrel"]))
                                          .replace("@RUNTIME_LICENSES@", runtime_recipe_licenses(selected))
                                          .replace("@PROVIDER_CAPABILITIES@", " ".join("'"+cap+"'" for cap in provider_capabilities(proof))))
    (args.output / "qualification-input.sha256").write_text(args.input_sha256 + "\n")
    marker.unlink()
    print("UNIFIED_NATIVE_PREBUILT_PACKAGING_READY (coherent app/client/consumers transaction required)")
    if deferred_consumers:
        print("DEFERRED_CONSUMERS="+",".join(sorted(deferred_consumers))+" (not claimed by this qualification)")


def main() -> None:
    global ROOT
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("input", "metadata", "vendor", "artifacts", "ui-root", "output"):
        parser.add_argument("--" + option, required=True, type=Path)
    parser.add_argument("--input-sha256", required=True)
    parser.add_argument("--source-root", type=Path, help="Exact separate compiled source (default: packaging source)")
    parser.add_argument("--retained-package-metadata", type=Path)
    parser.add_argument("--production-tree", type=Path)
    parser.add_argument("--release-artifacts", type=Path)
    parser.add_argument("--native-host-info", type=Path, help="Exact Cargo .rustc_info.json for host-native release artifact")
    parser.add_argument("--post-link-strip-proof", type=Path, help="Actual verified raw-to-final ordinary strip proof")
    parser.add_argument("--post-link-final-receipt", type=Path, help="Actual source/profile/raw/final release receipt")
    parser.add_argument("--post-link-raw-manifest", type=Path, help="Unmodified actual raw Cargo manifest and sibling receipts")
    parser.add_argument("--provider-api-proof", type=Path)
    parser.add_argument("--provider-client-library", type=Path)
    parser.add_argument("--consumer-readiness", type=Path)
    parser.add_argument("--consumer-artifacts", type=Path)
    args = parser.parse_args()
    if args.source_root is not None:
        ROOT = directory(args.source_root)
    receipt = json.loads(check(args.input, args.input_sha256).read_text())
    assemble_unified(args, receipt)


if __name__ == "__main__":
    main()
