#!/usr/bin/env python3
"""Full storage compatibility in a byte-identical disposable source copy."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

from runtime_common import RUST_PROFILE_OVERRIDES, run_command, sha_file, write_json
from verify_runtime_snapshot import safe_relative, verify

ORACLES = ("crates/hypercore/tests/js", "crates/hyperbee/tests/common/js", "crates/hyperdrive/tests/js")
GENERATED_COPY_DIRS = {"centeral/" + path + "/node_modules" for path in ORACLES}
GENERATED_COPY_DIRS.add("centeral/crates/hyperbee/tests/common/js/data")
PACKAGES = ("hypercore", "hyperbee", "hyperdrive-rs")
LIBRARIES = {name.replace("-", "_") for name in PACKAGES}
FEATURES = ",".join(("hypercore/tokio", "hypercore/sparse", "hypercore/replication",
                     "hypercore/shared-core", "hypercore/cache", "hypercore/js_interop_tests",
                     "hypercore/corestore", "hyperbee/corestore", "hyperdrive-rs/corestore",
                     "hyperdrive-rs/js_interop_tests"))
REQUIRED_TESTS = {
    ("hypercore", "js_interop"): ("hypercore_11_35_4_vectors_match_js",),
    ("hypercore", "corestore_js_interop"): ("high_level_corestore_factory_roundtrips_with_corestore_7_12_3",
                                            "alternates_one_corestore_directory_between_js_and_rust"),
    ("hypercore", "live_wire_interop"): ("rust_downloads_from_live_javascript_hypercore_channel",
                                         "javascript_downloads_from_live_rust_hypercore_channel"),
    ("hyperbee", "js_tests"): ("hello_world", "zero_to_one_hundred", "stream_in_same_order", "sub_database"),
    ("hyperbee", "disk"): ("mixed_binary_operations_are_byte_identical", "atomic_batch_is_byte_identical"),
    ("hyperdrive-rs", "js_interop"): ("javascript_corestore_and_rust_are_bidirectionally_compatible",),
    ("hyperdrive-rs", "wire_interop"): ("rust_drive_replicates_live_to_javascript_corestore",
                                         "rust_drive_bootstraps_and_downloads_live_javascript_corestore"),
}
SUMMARY = re.compile(r"^test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out;", re.M)


def inputs():
    path = Path(__file__).with_name("launcher-input.json")
    pins = json.loads(path.read_text())
    if pins.get("schema") != "centeral-storage-followon-v1" or pins.get("repository") != "SmallThingz/centeral":
        raise RuntimeError("unexpected storage launcher schema/repository")
    for key, length in (("runtime_commit", 40), ("source_manifest_sha256", 64), ("cargo_lock_sha256", 64)):
        if not re.fullmatch("[0-9a-f]{" + str(length) + "}", pins.get(key, "")):
            raise RuntimeError("missing immutable input: " + key)
    if (pins.get("node_version"), pins.get("rust_version"), pins.get("source_files"), pins.get("auxiliary_files")) != ("v24.9.0", "1.99.0", 509, 11):
        raise RuntimeError("unexpected toolchain or source inventory")
    locks = pins.get("node_locks", {})
    if set(locks) != set(ORACLES) or any(not re.fullmatch(r"[0-9a-f]{64}", value) for value in locks.values()):
        raise RuntimeError("three immutable storage oracle locks are required")
    return pins, sha_file(path)


def check_source(root, pins):
    result = verify(root, pins["source_manifest_sha256"])
    manifest = json.loads((root / "source-snapshot.json").read_text())
    if (len(manifest["files"]), len(manifest["auxiliary_files"])) != (pins["source_files"], pins["auxiliary_files"]):
        raise RuntimeError("source inventory differs")
    if sha_file(root / "centeral/Cargo.lock") != pins["cargo_lock_sha256"]:
        raise RuntimeError("Cargo lock differs")
    for oracle, digest in pins["node_locks"].items():
        if sha_file(root / "centeral" / oracle / "package-lock.json") != digest:
            raise RuntimeError("Node oracle lock differs: " + oracle)
    return result


def copy_source(root, destination):
    manifest = json.loads((root / "source-snapshot.json").read_text())
    destination.mkdir(exist_ok=False)
    names = [item["path"] for item in manifest["files"] + manifest["auxiliary_files"]]
    names += ["source-snapshot.json", ".snapshot-isolated"]
    for name in names:
        relative = safe_relative(name)
        target = destination / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(root / relative, target)
    return verify_copy(root, destination)


def verify_copy(root, copy):
    """Hash every original input; generated allowances apply only to the copy."""
    manifest = json.loads((root / "source-snapshot.json").read_text())
    entries = manifest["files"] + manifest["auxiliary_files"]
    expected = {entry["path"] for entry in entries} | {"source-snapshot.json", ".snapshot-isolated"}
    for name in expected:
        relative = safe_relative(name)
        path = copy / relative
        if any((copy / parent).is_symlink() for parent in (relative, *relative.parents)):
            raise RuntimeError("copied source input contains symlink: " + name)
        if not path.is_file() or sha_file(path) != sha_file(root / relative):
            raise RuntimeError("copied source differs: " + name)
    for directory, dirs, files in os.walk(copy):
        prefix = Path(directory).relative_to(copy)
        for name in list(dirs):
            relative = (prefix / name).as_posix()
            if (copy / relative).is_symlink():
                raise RuntimeError("generated directory is a symlink: " + relative)
            if relative in GENERATED_COPY_DIRS:
                dirs.remove(name)
        for name in files:
            relative = (prefix / name).as_posix()
            if relative not in expected:
                raise RuntimeError("unexpected generated source-copy output: " + relative)
    return {"verified_files": len(expected), "source_manifest_sha256": sha_file(copy / "source-snapshot.json"),
            "allowed_generated_directories": sorted(GENERATED_COPY_DIRS)}


def cargo_events(text):
    for line in text.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if isinstance(event, dict):
            yield event


def event_package(event):
    # Modern Cargo package IDs end in either #name@version or /name#version.
    ident = event.get("package_id", "")
    fragment = ident.rsplit("#", 1)[-1]
    return fragment.split("@", 1)[0] if "@" in fragment else ident.rsplit("#", 1)[0].rsplit("/", 1)[-1]


def validate_suite_log(text):
    if "test result: FAILED" in text:
        raise RuntimeError("failed Rust suite summary")
    summaries = [tuple(map(int, row)) for row in SUMMARY.findall(text)]
    if not summaries or any(row[1] or row[3] or row[4] for row in summaries):
        raise RuntimeError("failed, measured, filtered or absent suite summary")
    built = {}
    for event in cargo_events(text):
        if event.get("reason") != "compiler-artifact" or not event.get("profile", {}).get("test") or not event.get("executable"):
            continue
        package = event_package(event)
        target = event["target"]
        if package not in PACKAGES or "bench" in target["kind"]:
            raise RuntimeError("unexpected test/benchmark target")
        name = Path(event["executable"]).name
        if name in built and built[name]["executable"] != event["executable"]:
            raise RuntimeError("ambiguous executable basename")
        built[name] = {"package": package, "name": target["name"], "kind": target["kind"], "executable": event["executable"]}
    if {item["name"] for item in built.values() if item["kind"] == ["lib"]} != LIBRARIES:
        raise RuntimeError("missing selected library harness")
    headers = list(re.finditer(r"^\s*(?:Running .+ \(([^()\r\n]+)\)|Doc-tests (\S+))\s*$", text, re.M))
    ran, docs, required = set(), set(), []
    for index, header in enumerate(headers):
        block = text[header.end():headers[index + 1].start() if index + 1 < len(headers) else len(text)]
        if len(SUMMARY.findall(block)) != 1:
            raise RuntimeError("target lacks exactly one successful completion")
        if header.group(2):
            name = header.group(2)
            if name in docs:
                raise RuntimeError("duplicate doc-test target")
            docs.add(name)
            continue
        name = Path(header.group(1)).name
        if name not in built or name in ran:
            raise RuntimeError("unbuilt or duplicate executed target")
        ran.add(name)
        target = built[name]
        for test in REQUIRED_TESTS.get((target["package"], target["name"]), ()):
            if len(re.findall(r"^test " + re.escape(test) + r" \.\.\. ok\s*$", block, re.M)) != 1:
                raise RuntimeError("required oracle test did not pass exactly once: " + test)
            required.append(target["package"] + "::" + target["name"] + "::" + test)
    if ran != set(built) or docs != LIBRARIES or len(headers) != len(summaries):
        raise RuntimeError("not every selected test/doc-test target completed")
    if len(required) != sum(map(len, REQUIRED_TESTS.values())):
        raise RuntimeError("required real-Node compatibility tests incomplete")
    return {"passed": sum(row[0] for row in summaries), "ignored": sum(row[2] for row in summaries),
            "measured": 0, "filtered_out": 0, "summaries": len(summaries),
            "required_tests_passed": required, "test_executables": list(built.values())}


def native_inventory(target):
    return {str(path.relative_to(target)): {"bytes": path.stat().st_size, "sha256": sha_file(path)}
            for path in sorted(target.glob("debug/build/rust-librocksdb-sys-*/out/librocksdb.a"))}


def rocksdb_metadata(text, root, target):
    outputs = {Path(event["out_dir"]).resolve() for event in cargo_events(text)
               if event.get("reason") == "build-script-executed" and event_package(event) == "rust-librocksdb-sys"}
    if len(outputs) != 1:
        raise RuntimeError("require exactly one emitted RocksDB native build")
    output = outputs.pop()
    if not output.is_relative_to(target.resolve()):
        raise RuntimeError("native build output escapes owned target")
    metadata = output.parent / "output"
    fields = {}
    for line in metadata.read_text().splitlines():
        for key in ("root", "include"):
            prefix = "cargo::metadata=" + key + "="
            if line.startswith(prefix):
                fields.setdefault(key, set()).add(line[len(prefix):])
    if set(fields) != {"root", "include"} or any(len(values) != 1 for values in fields.values()):
        raise RuntimeError("missing or ambiguous emitted RocksDB root/include metadata")
    library = Path(next(iter(fields["root"]))).resolve()
    include = Path(next(iter(fields["include"]))).resolve()
    if not library.is_relative_to(target.resolve()) or not include.is_relative_to(root.resolve()):
        raise RuntimeError("emitted native metadata escapes owned build inputs")
    archive, header = library / "librocksdb.a", include / "rocksdb/c.h"
    if library != output or not archive.is_file() or not header.is_file():
        raise RuntimeError("emitted native build is not the exact static archive")
    return {"ROCKSDB_LIB_DIR": str(library), "ROCKSDB_INCLUDE_DIR": str(include), "ROCKSDB_STATIC": "1"}, {
        "metadata_path": str(metadata.relative_to(root)), "metadata_sha256": sha_file(metadata),
        "archive_path": str(archive.relative_to(root)), "archive_sha256": sha_file(archive),
        "header_path": str(header.relative_to(root)), "header_sha256": sha_file(header)}


def qualify():
    root = Path(os.environ["QUALIFICATION_ROOT"])
    evidence = Path(os.environ["QUALIFICATION_EVIDENCE"])
    pins, digest = inputs()
    helper_names = ("storage_qualify.py", "storage_cgroup.py", "runtime_common.py", "verify_runtime_snapshot.py", "launcher-input.json")
    helpers = Path(__file__).parent
    record = {"status": "failed", "started_unix": time.time(), "inputs": pins, "input_sha256": digest,
              "peeroxide_workspace_tests": False, "application_builds": False, "physical_device_run": False,
              "criterion_execution": False, "v1_migration_coverage": "unproven: no independently pinned historical Node oracle"}
    code, before, copy = 1, None, root / "build/storage-source"
    try:
        before = check_source(root, pins)
        record["source_before"] = before
        record["helpers_before"] = {name: sha_file(helpers / name) for name in helper_names}
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True, timeout=30).strip()
        if head != pins["runtime_commit"] or os.environ["GITHUB_REPOSITORY"] != pins["repository"]:
            raise RuntimeError("candidate checkout does not match pinned source")
        record["origin"] = {"repository": pins["repository"], "candidate_commit": head,
                            "launcher_commit": os.environ["GITHUB_SHA"], "run_id": os.environ["GITHUB_RUN_ID"],
                            "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"]}
        if {key: os.environ.get(key) for key in RUST_PROFILE_OVERRIDES} != RUST_PROFILE_OVERRIDES:
            raise RuntimeError("missing debug-info-only profile overrides")
        record["rust_profile_overrides"] = dict(RUST_PROFILE_OVERRIDES)
        node = shutil.which("node")
        if not node:
            raise RuntimeError("pinned real Node is required")
        node = str(Path(node).resolve())
        npm = Path(node).with_name("npm")
        if not npm.is_file():
            raise RuntimeError("matching npm is required")
        result = run_command("node-identity", [node, "-p", "JSON.stringify({version:process.version,name:process.release.name,bun:Boolean(process.versions.bun),executable:process.execPath})"], cwd=root, timeout=30)
        identity = json.loads((root / result["log"]).read_text())
        if identity["version"] != pins["node_version"] or identity["name"] != "node" or identity["bun"] is not False:
            raise RuntimeError("pinned real Node runtime required")
        record["node"] = identity
        run_command("npm-version", [npm, "--version"], cwd=root, timeout=30)
        rust = run_command("rustc-version", ["rustc", "-vV"], cwd=root, timeout=30)
        if "release: " + pins["rust_version"] + "\n" not in (root / rust["log"]).read_text():
            raise RuntimeError("unexpected Rust compiler")
        run_command("cargo-version", ["cargo", "--version"], cwd=root, timeout=30)
        record["copy_before"] = copy_source(root, copy)
        workspace = copy / "centeral"
        env = {**os.environ, **{key: node for key in ("HOLEPUNCH_NODE", "HYPERCORE_NODE", "HYPERBEE_NODE", "HYPERDRIVE_NODE")},
               "PATH": str(Path(node).parent) + os.pathsep + os.environ["PATH"], "npm_config_ignore_scripts": "true",
               "MAKEFLAGS": r"JS_INSTALL=npm\ ci\ --ignore-scripts\ --no-audit\ --no-fund"}
        record["oracles"] = {}
        for oracle in ORACLES:
            directory = workspace / oracle
            label = oracle.split("/")[1]
            run_command(label + "-oracle-install", [npm, "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=directory, env=env, timeout=600)
            if sha_file(directory / "package-lock.json") != pins["node_locks"][oracle]:
                raise RuntimeError("Node installation changed pinned lock")
            expected = json.loads((directory / "package.json").read_text())["dependencies"]
            js = "const fs=require('fs'),path=require('path');const names=JSON.parse(process.argv[1]);const result={};for(const name of Object.keys(names)){require(name);result[name]=JSON.parse(fs.readFileSync(path.join(process.cwd(),'node_modules',name,'package.json'),'utf8')).version;}process.stdout.write(JSON.stringify(result));"
            loaded = run_command(label + "-oracle-load", [node, "-e", js, json.dumps(expected)], cwd=directory, env=env, timeout=60)
            actual = json.loads((root / loaded["log"]).read_text())
            if actual != expected:
                raise RuntimeError("loaded Node oracle versions differ")
            native = [{"path": str(path.relative_to(directory)), "bytes": path.stat().st_size, "sha256": sha_file(path)}
                      for path in sorted((directory / "node_modules").rglob("*.node")) if path.is_file()]
            if not native:
                raise RuntimeError("required native prebuilds absent; lifecycle scripts remain disabled")
            record["oracles"][oracle] = {"versions": actual, "lock_sha256": pins["node_locks"][oracle],
                                         "install_scripts": False, "native_prebuilds": native}
        smoke = run_command("hypercore-storage-oracle-smoke", ["bash", "crates/hypercore/tools/oracle-smoke.sh"], cwd=workspace, env=env, timeout=120)
        if (root / smoke["log"]).read_text().splitlines().count("oracle smoke: ok") != 1:
            raise RuntimeError("storage oracle smoke lacks exact completion")
        # Generate the exact existing fixture once; later test-side Make calls
        # retain the pinned ci override and disabled lifecycle scripts.
        run_command("hyperbee-oracle-fixture", ["make", "data"], cwd=workspace / ORACLES[1], env=env, timeout=180)
        run_command("hyperbee-oracle-fixture-current", ["make", "-q", "data"], cwd=workspace / ORACLES[1], env=env, timeout=30)
        base = ["--locked", "--no-default-features", *[arg for package in PACKAGES for arg in ("-p", package)], "--features", FEATURES]
        run_command("storage-clean-owned", ["cargo", "clean", "--locked", *[arg for package in (*PACKAGES, "rocksdb-background") for arg in ("-p", package)]], cwd=workspace, env=env, timeout=300)
        suite = run_command("storage-compatibility-tests", ["cargo", "test", *base, "--message-format=json", "--", "--test-threads=1"], cwd=workspace, env=env, timeout=5100)
        text = (root / suite["log"]).read_text(errors="replace")
        summary = validate_suite_log(text)
        target = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
        for item in summary["test_executables"]:
            binary = Path(item.pop("executable")).resolve()
            if not binary.is_relative_to(target) or not binary.is_file():
                raise RuntimeError("test executable escapes owned target")
            item.update({"path": str(binary.relative_to(root)), "bytes": binary.stat().st_size, "sha256": sha_file(binary)})
        record["suite"] = summary
        write_json(evidence / "storage-suite-completion.json", summary)
        native_env, record["native_reuse"] = rocksdb_metadata(text, root, target)
        record["native_before_reuse"] = native_inventory(target)
        env.update(native_env)
        run_command("storage-all-targets-check", ["cargo", "check", *base, "--all-targets"], cwd=workspace, env=env, timeout=1200)
        run_command("storage-production-panic-lints", ["cargo", "clippy", *base, "-p", "rocksdb-background", "--lib", "--no-deps", "--", "-A", "warnings",
                    *[arg for lint in ("unwrap_used", "expect_used", "panic", "unreachable", "todo", "unimplemented") for arg in ("-D", "clippy::" + lint)]], cwd=workspace, env=env, timeout=900)
        record["native_after_reuse"] = native_inventory(target)
        if record["native_before_reuse"] != record["native_after_reuse"]:
            raise RuntimeError("all-target check or panic lint rebuilt/replaced RocksDB archive")
        run_command("hypercore-async-std-check", ["cargo", "check", "--locked", "-p", "hypercore", "--no-default-features", "--features", "async-std,sparse,replication,shared-core,cache"], cwd=workspace, env=env, timeout=900)
        code = 0
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
    finally:
        try:
            record["source_after"] = check_source(root, pins)
            record["helpers_after"] = {name: sha_file(helpers / name) for name in helper_names}
            if before is None or record["source_after"] != before or record["helpers_after"] != record.get("helpers_before"):
                raise RuntimeError("candidate source or helper inputs changed")
            if copy.exists():
                record["copy_after"] = verify_copy(root, copy)
                if record["copy_after"] != record.get("copy_before"):
                    raise RuntimeError("copied source inputs changed")
        except Exception as error:
            record["source_guard_error"] = str(error)
            code = 1
        record.update({"finished_unix": time.time(), "exit_code": code, "status": "success" if code == 0 else "failed"})
        write_json(evidence / "storage-result.json", record)
    return code


if __name__ == "__main__":
    if sys.argv[1:] == ["inputs"]:
        pins, digest = inputs()
        if os.environ.get("GITHUB_OUTPUT"):
            with Path(os.environ["GITHUB_OUTPUT"]).open("a") as stream:
                stream.write("runtime_commit=" + pins["runtime_commit"] + "\ninput_sha256=" + digest + "\n")
        print(json.dumps({"runtime_commit": pins["runtime_commit"], "input_sha256": digest}, sort_keys=True))
        raise SystemExit(0)
    if sys.argv[1:] != ["storage"]:
        raise SystemExit("usage: storage_qualify.py inputs|storage")
    raise SystemExit(qualify())
