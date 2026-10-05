#!/usr/bin/env python3
"""Build/test exact sources inside the already-verified private hard cgroup."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from runtime_common import RUST_PROFILE_OVERRIDES, artifact, run_command, sha_file, write_json
from verify_runtime_snapshot import verify

PACKAGES = {"centeral": ["centeral", "centeral-core", "centeral-sdk", "centeral-android-bridge"],
            "centeralssh": ["centeralssh", "centeralssh-core"],
            "centeralsync": ["centeralsync", "centeralsync-core"]}

def origin(root):
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    if commit != os.environ["GITHUB_SHA"]:
        raise RuntimeError("checkout does not match the hosted workflow commit")
    return {"kind": "github-actions", "repository": os.environ["GITHUB_REPOSITORY"],
            "snapshot_commit": commit, "run_id": os.environ["GITHUB_RUN_ID"],
            "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"],
            "run_url": os.environ["GITHUB_SERVER_URL"] + "/" + os.environ["GITHUB_REPOSITORY"]
                       + "/actions/runs/" + os.environ["GITHUB_RUN_ID"]}

def clean_workspace(root, platform):
    # Dependency caches are reusable; every first-party package must compile anew.
    for project, packages in PACKAGES.items():
        args = ["cargo", "clean", "--locked", "--manifest-path", project + "/Cargo.toml"]
        for package in packages:
            args += ["-p", package]
        run_command(project + "-invalidate-workspace-cache", args, cwd=root)
        if platform == "android":
            run_command(project + "-invalidate-android-workspace-cache",
                        args + ["--target", "aarch64-linux-android"], cwd=root)

def linux(root, evidence):
    artifacts = []
    run_command("python-proof-safety", ["python3", "-B", "scripts/test_android_proof.py"], cwd=root / "centeral")
    for project, packages in PACKAGES.items():
        base = ["--locked", "--manifest-path", project + "/Cargo.toml"]
        selectors = ["--workspace"] if project != "centeral" else [arg for p in packages for arg in ("-p", p)]
        tests = ["cargo", "test", *base, *selectors]
        if project != "centeral":
            tests += ["--all-targets"]
        run_command(project + "-tests", tests, cwd=root, timeout=2400)
        run_command(project + "-clippy", ["cargo", "clippy", *base, *selectors,
                    "--all-targets", "--all-features", "--no-deps", "--", "-D", "warnings"], cwd=root)
        binaries = ["centeral", "centeral-tui"] if project == "centeral" else [project]
        run_command(project + "-release-build", ["cargo", "build", *base, "-p", project,
                    "--release", *[arg for name in binaries for arg in ("--bin", name)]], cwd=root)
        for name in binaries:
            destination = evidence / "artifacts" / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(Path(os.environ["CARGO_TARGET_DIR"]) / "release" / name, destination)
            artifacts.append(artifact(root, destination, project=project, kind="desktop-executable"))
    built = run_command("physical-test-build", ["cargo", "test", "--locked", "--release",
            "--manifest-path", "centeral/Cargo.toml", "-p", "centeral", "--no-default-features",
            "--test", "live_android_pairing", "--no-run", "--message-format=json"], cwd=root)
    executables = set()
    for line in (root / built["log"]).read_text(errors="replace").splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if (event.get("reason") == "compiler-artifact" and event.get("target", {}).get("name") == "live_android_pairing"
                and event.get("executable")):
            executables.add(event["executable"])
    if len(executables) != 1:
        raise RuntimeError("could not identify one real compiled physical Android test executable")
    destination = evidence / "artifacts/live_android_pairing"
    shutil.copy2(next(iter(executables)), destination)
    artifacts.append(artifact(root, destination, project="centeral", kind="physical-test-executable"))
    built = run_command("namespace-worker-build", ["cargo", "test", "--locked", "--release",
            "--manifest-path", "centeral/Cargo.toml", "-p", "centeral", "--no-default-features",
            "--lib", "--no-run", "--message-format=json"], cwd=root)
    executables = set()
    for line in (root / built["log"]).read_text(errors="replace").splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if (event.get("reason") == "compiler-artifact" and event.get("target", {}).get("name") == "centeral"
                and event.get("profile", {}).get("test") is True and event.get("executable")):
            executables.add(event["executable"])
    if len(executables) != 1:
        raise RuntimeError("could not identify one compiled namespace test worker")
    destination = evidence / "artifacts/centeral-namespace-worker"
    shutil.copy2(next(iter(executables)), destination)
    artifacts.append(artifact(root, destination, project="centeral", kind="namespace-worker-executable"))
    run_command("linux-glibc-version", ["ldd", "--version"], cwd=root)
    for item in artifacts:
        path = root / item["path"]
        run_command("linux-ldd-" + path.name, ["ldd", str(path)], cwd=root)
    return {"artifacts": artifacts, "physical_device_run": False, "desktop_ui_run": False}

def main(platform):
    root = Path(os.environ["QUALIFICATION_ROOT"])
    evidence = Path(os.environ["QUALIFICATION_EVIDENCE"])
    record = {"schema": "centeral-hosted-build-v1", "status": "failed", "platform": platform,
              "started_unix": time.time(), "artifacts": []}
    code = 1
    before = None
    try:
        record["rust_profile_overrides"] = {key: os.environ.get(key) for key in RUST_PROFILE_OVERRIDES}
        if record["rust_profile_overrides"] != RUST_PROFILE_OVERRIDES:
            raise RuntimeError("required hosted Rust dev/test debug-info overrides were not exported")
        before = verify(root)
        record["source_before"] = before
        record["origin"] = origin(root)
        run_command("rustc-version", ["rustc", "-vV"], cwd=root)
        run_command("cargo-version", ["cargo", "--version"], cwd=root)
        clean_workspace(root, platform)
        if platform == "linux":
            result = linux(root, evidence)
        else:
            from android_build import run
            result = run(root, evidence)
        record["details"] = result
        record["artifacts"] = result["artifacts"]
        code = 0
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
    finally:
        try:
            record["source_after"] = verify(root, before["manifest_sha256"] if before else None)
        except Exception as error:
            record["source_guard_error"] = type(error).__name__ + ": " + str(error)
            code = 1
        record["finished_unix"] = time.time()
        record["build_exit_code"] = code
        record["status"] = "success" if code == 0 else "failed"
        write_json(evidence / "hosted-build-receipt.json", record)
    return code

if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))

