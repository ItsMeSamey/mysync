#!/usr/bin/env python3
"""Standalone Peeroxide graph against an unchanged, pinned combined snapshot."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

from runtime_common import RUST_PROFILE_OVERRIDES, run_command, sha_file, write_json
from verify_runtime_snapshot import verify

EXPECTED_PACKAGES = {"libudx", "peeroxide-dht", "peeroxide"}
REQUIRED_TESTS = {
    "peeroxide_dht": ("secret_stream::tests::oversized_write_preserves_cipher_state",
                      "secret_stream::tests::oversized_udx_write_preserves_cipher_state"),
    "secret_stream_interop": ("rust_initiator_node_responder",),
    "hyperswarm_interop": ("hyperswarm_cross_language_connect",),
}
SUMMARY = re.compile(r"^test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out;", re.M)


def inputs():
    path = Path(__file__).with_name("launcher-input.json")
    value = json.loads(path.read_text())
    if value.get("schema") != "centeral-peeroxide-followon-v1":
        raise RuntimeError("unexpected launcher input schema")
    for key, length in (("runtime_commit", 40), ("source_manifest_sha256", 64),
                        ("cargo_lock_sha256", 64), ("node_lock_sha256", 64)):
        if not re.fullmatch("[0-9a-f]{" + str(length) + "}", value.get(key, "")):
            raise RuntimeError("missing immutable input: " + key)
    if value.get("repository") != "SmallThingz/centeral" or value.get("node_version") != "v24.9.0" or value.get("rust_version") != "1.99.0":
        raise RuntimeError("unexpected repository or toolchain pin")
    if tuple(value.get(key) for key in ("source_files", "auxiliary_files", "peeroxide_source_files")) != (509, 11, 185):
        raise RuntimeError("unexpected source inventory")
    return value, sha_file(path)


def check_source(root, pins):
    result = verify(root, pins["source_manifest_sha256"])
    manifest = json.loads((root / "source-snapshot.json").read_text())
    if len(manifest["files"]) != pins["source_files"] or len(manifest["auxiliary_files"]) != pins["auxiliary_files"]:
        raise RuntimeError("unexpected source file counts")
    selected = [item for item in manifest["files"] if item["path"].startswith("centeral/crates/peeroxide/")]
    if len(selected) != pins["peeroxide_source_files"]:
        raise RuntimeError("unexpected Peeroxide source inventory")
    for path, key in (("Cargo.lock", "cargo_lock_sha256"), ("tests/node/package-lock.json", "node_lock_sha256")):
        if sha_file(root / "centeral/crates/peeroxide" / path) != pins[key]:
            raise RuntimeError("pinned dependency lock differs: " + path)
    return result


def validate_suite_log(text):
    """Require actual harness completion, including the changed and Node paths."""
    if "test result: FAILED" in text:
        raise RuntimeError("failed Rust test summary")
    summaries = [tuple(map(int, match)) for match in SUMMARY.findall(text)]
    if not summaries or any(row[1] != 0 or row[4] != 0 for row in summaries):
        raise RuntimeError("failed, filtered, or missing complete suite summaries")
    executables = {}
    packages = set()
    for line in text.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        if (event.get("reason") == "compiler-artifact" and event.get("profile", {}).get("test") is True
                and event.get("executable")):
            target = event["target"]
            executables[event["executable"]] = {"name": target["name"], "kind": target["kind"], "package_id": event["package_id"]}
            if target["kind"] == ["lib"]:
                packages.add(target["name"].replace("_", "-"))
    if packages != EXPECTED_PACKAGES or len(summaries) < len(executables):
        raise RuntimeError("workspace test execution inventory is incomplete")
    if not {item["name"] for item in executables.values()}.issuperset({"secret_stream_interop", "hyperswarm_interop"}):
        raise RuntimeError("required Node integration targets were not built")
    # Bind same-named tests to the owning target: Protomux and SecretStream
    # intentionally both define rust_initiator_node_responder.
    by_basename = {Path(path).name: item for path, item in executables.items()}
    if len(by_basename) != len(executables):
        raise RuntimeError("ambiguous test executable basenames")
    headers = list(re.finditer(r"^\s*(?:Running .+ \(([^()\r\n]+)\)|Doc-tests (\S+))\s*$", text, re.M))
    ran, docs, passed_names = set(), set(), []
    for index, header in enumerate(headers):
        block = text[header.end():headers[index + 1].start() if index + 1 < len(headers) else len(text)]
        if len(SUMMARY.findall(block)) != 1:
            raise RuntimeError("test target lacks exactly one successful completion")
        if header.group(2):
            name = header.group(2).replace("_", "-")
            if name in docs:
                raise RuntimeError("duplicate doc-test target")
            docs.add(name)
            continue
        binary = Path(header.group(1)).name
        if binary not in by_basename or binary in ran:
            raise RuntimeError("unbuilt or duplicate executed test target")
        ran.add(binary)
        target = by_basename[binary]["name"]
        for name in REQUIRED_TESTS.get(target, ()):
            matches = re.findall(r"^test " + re.escape(name) + r" \.\.\. ok\s*$", block, re.M)
            if len(matches) != 1:
                raise RuntimeError("required test did not complete exactly once: " + target + "::" + name)
            passed_names.append(target + "::" + name)
    if ran != set(by_basename) or docs != EXPECTED_PACKAGES or len(summaries) != len(headers):
        raise RuntimeError("not every compiled target and workspace doc-test completed")
    if len(passed_names) != sum(map(len, REQUIRED_TESTS.values())):
        raise RuntimeError("required regression/Node integration tests are incomplete")
    # Ordinary cargo test also runs doc-tests; preserve their summaries rather
    # than claiming ignored public-network tests passed.
    return {"required_tests_passed": passed_names, "summaries": len(summaries),
            "passed": sum(row[0] for row in summaries), "ignored": sum(row[2] for row in summaries),
            "measured": sum(row[3] for row in summaries), "filtered_out": 0,
            "test_executables": executables}


def qualify():
    root = Path(os.environ["QUALIFICATION_ROOT"])
    evidence = Path(os.environ["QUALIFICATION_EVIDENCE"])
    pins, pin_sha = inputs()
    helpers = Path(__file__).parent
    helper_names = ("peeroxide_qualify.py", "peeroxide_cgroup.py", "runtime_common.py",
                    "verify_runtime_snapshot.py", "launcher-input.json")
    before = None
    record = {"status": "failed", "started_unix": time.time(), "inputs": pins,
              "input_sha256": pin_sha, "application_builds": False,
              "public_network_tests": False, "physical_device_run": False}
    code = 1
    try:
        before = check_source(root, pins)
        record["source_before"] = before
        record["helpers_before"] = {name: sha_file(helpers / name) for name in helper_names}
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True, timeout=30).strip()
        if head != pins["runtime_commit"] or os.environ["GITHUB_REPOSITORY"] != pins["repository"]:
            raise RuntimeError("candidate checkout does not match pinned source")
        record["origin"] = {"repository": os.environ["GITHUB_REPOSITORY"], "candidate_commit": head,
                            "launcher_commit": os.environ["GITHUB_SHA"], "run_id": os.environ["GITHUB_RUN_ID"],
                            "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"]}
        if {key: os.environ.get(key) for key in RUST_PROFILE_OVERRIDES} != RUST_PROFILE_OVERRIDES:
            raise RuntimeError("missing debug-info-only build profile overrides")
        record["rust_profile_overrides"] = dict(RUST_PROFILE_OVERRIDES)
        node = shutil.which("node")
        npm = shutil.which("npm")
        if not node or not npm:
            raise RuntimeError("real Node and npm are required")
        node_result = run_command("node-identity", [node, "-p", "JSON.stringify({version:process.version,name:process.release.name,bun:Boolean(process.versions.bun),executable:process.execPath})"], cwd=root, timeout=30)
        identity = json.loads((root / node_result["log"]).read_text())
        if identity["version"] != pins["node_version"] or identity["name"] != "node" or identity["bun"] is not False:
            raise RuntimeError("pinned real Node runtime required")
        record["node"] = identity
        run_command("npm-version", [npm, "--version"], cwd=root, timeout=30)
        rust = run_command("rustc-version", ["rustc", "-vV"], cwd=root, timeout=30)
        if "release: " + pins["rust_version"] + "\n" not in (root / rust["log"]).read_text():
            raise RuntimeError("unexpected Rust compiler")
        run_command("cargo-version", ["cargo", "--version"], cwd=root, timeout=30)
        workspace = root / "centeral/crates/peeroxide"
        oracle = workspace / "tests/node"
        dependencies = root / "build/peeroxide-node"
        dependencies.mkdir(exist_ok=False)
        for name in ("package.json", "package-lock.json"):
            shutil.copyfile(oracle / name, dependencies / name)
        env = {**os.environ, "HOLEPUNCH_NODE": node, "PEEROXIDE_NODE": node,
               "NODE_PATH": str(dependencies / "node_modules"), "npm_config_ignore_scripts": "true"}
        run_command("node-oracle-install", [npm, "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=dependencies, env=env, timeout=600)
        if sha_file(dependencies / "package-lock.json") != pins["node_lock_sha256"]:
            raise RuntimeError("Node installation changed its pinned lock")
        expected_versions = json.loads((oracle / "package.json").read_text())["dependencies"]
        js = "const fs=require('fs'),path=require('path');const names=JSON.parse(process.argv[1]);const result={};for(const name of Object.keys(names)){require(name);result[name]=JSON.parse(fs.readFileSync(path.join(process.cwd(),'node_modules',name,'package.json'),'utf8')).version;}process.stdout.write(JSON.stringify(result));"
        loaded = run_command("node-oracle-load", [node, "-e", js, json.dumps(expected_versions)], cwd=dependencies, env=env, timeout=60)
        actual_versions = json.loads((root / loaded["log"]).read_text())
        if actual_versions != expected_versions:
            raise RuntimeError("loaded Node oracle versions differ from pinned package.json")
        native = [{"path": str(path.relative_to(dependencies)), "sha256": sha_file(path), "bytes": path.stat().st_size}
                  for path in sorted(dependencies.rglob("*.node")) if path.is_file()]
        if not native:
            raise RuntimeError("oracle requires prebuilt native addons; lifecycle scripts stay disabled")
        record["oracle"] = {"versions": actual_versions, "package_lock_sha256": pins["node_lock_sha256"],
                            "install_scripts": False, "native_prebuilds": native}
        base = ["--manifest-path", "centeral/crates/peeroxide/Cargo.toml", "--locked"]
        run_command("peeroxide-clean-owned", ["cargo", "clean", *base, "-p", "libudx", "-p", "peeroxide-dht", "-p", "peeroxide"], cwd=root, env=env, timeout=300)
        suite = run_command("peeroxide-workspace-tests", ["cargo", "test", *base, "--workspace", "--message-format=json", "--", "--test-threads=1"], cwd=root, env=env, timeout=3600)
        summary = validate_suite_log((root / suite["log"]).read_text(errors="replace"))
        binaries = []
        target = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
        for name, item in summary.pop("test_executables").items():
            binary = Path(name).resolve()
            if not binary.is_relative_to(target) or not binary.is_file():
                raise RuntimeError("test executable lies outside the owned target directory")
            binaries.append({**item, "path": str(binary.relative_to(root)), "sha256": sha_file(binary), "bytes": binary.stat().st_size})
        summary["test_executables"] = binaries
        record["suite"] = summary
        write_json(evidence / "peeroxide-suite-completion.json", summary)
        run_command("peeroxide-all-targets-check", ["cargo", "check", *base, "--workspace", "--all-targets"], cwd=root, env=env, timeout=900)
        run_command("peeroxide-production-panic-lints", ["cargo", "clippy", *base, "--workspace", "--lib", "--bins", "--", "-A", "warnings",
                    *[arg for lint in ("unwrap_used", "expect_used", "panic", "unreachable", "todo", "unimplemented") for arg in ("-D", "clippy::" + lint)]], cwd=root, env=env, timeout=1200)
        code = 0
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
    finally:
        try:
            record["source_after"] = check_source(root, pins)
            record["helpers_after"] = {name: sha_file(helpers / name) for name in helper_names}
            if before is None or record["source_after"] != before or record["helpers_after"] != record.get("helpers_before"):
                raise RuntimeError("source or helper inputs changed during qualification")
        except Exception as error:
            record["source_guard_error"] = str(error)
            code = 1
        record["finished_unix"] = time.time()
        record["exit_code"] = code
        record["status"] = "success" if code == 0 else "failed"
        write_json(evidence / "peeroxide-result.json", record)
    return code


if __name__ == "__main__":
    if sys.argv[1:] == ["inputs"]:
        pins, digest = inputs()
        if os.environ.get("GITHUB_OUTPUT"):
            with Path(os.environ["GITHUB_OUTPUT"]).open("a") as stream:
                stream.write("runtime_commit=" + pins["runtime_commit"] + "\n")
                stream.write("input_sha256=" + digest + "\n")
        print(json.dumps({"runtime_commit": pins["runtime_commit"], "input_sha256": digest}, sort_keys=True))
        raise SystemExit(0)
    if sys.argv[1:] != ["peeroxide"]:
        raise SystemExit("usage: peeroxide_qualify.py inputs|peeroxide")
    raise SystemExit(qualify())
