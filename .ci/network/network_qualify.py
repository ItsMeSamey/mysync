#!/usr/bin/env python3
"""Authenticate an existing build and qualify only private emulated networks."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import time
import zipfile

MEMORY = 6 * 1024 ** 3
WORKER = "build/evidence/linux/artifacts/centeral-namespace-worker"
IMPORTED_FILES = {"source-snapshot.json", WORKER} | {
    "build/evidence/linux/" + name for name in (
        "hosted-build-receipt.json", "hosted-cgroup-receipt.json", "cgroup-result.json",
        "namespace-worker-build.log", "namespace-worker-build.json", "namespace-worker-build.child-exit.json",
        "linux-glibc-version.log", "linux-ldd-centeral-namespace-worker.log",
    )
}
CASES = {
    "cross-network-account-connection", "file-replication-integrity", "tcp-tunnel-2MiB",
    "simultaneous-8MiB-tcp-tunnels", "active-duplex-udp-outage", "suspend-offline-writes-resume",
    "six-recovery-cycles-resource-bounds", "one-provider-restart-and-replay",
    "short-udp-outage-recovery", "extended-udp-outage-recovery",
    "automatic-local-address-handover", "both-providers-restart-and-replay",
}
PUBLIC_TESTS = (
    ("public-encrypted-frames", "net::tests::two_peeroxide_instances_exchange_encrypted_frames", 120),
    ("public-service-kv-tcp", "service::tests::two_real_peers_replicate_kv_and_relay_tcp", 240),
)

class FatalLaunchError(RuntimeError):
    pass

class LaunchTimeout(FatalLaunchError):
    pass

def sha(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def write(path, record):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    pending = path.with_suffix(path.suffix + ".pending")
    pending.write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")
    pending.replace(path)

def validate_inputs(value):
    expected = {"schema", "runtime_run_id", "runtime_commit", "include_relay"}
    if (not isinstance(value, dict) or set(value) != expected
            or value.get("schema") != "centeral-network-launcher-input-v1"
            or not isinstance(value.get("runtime_run_id"), str)
            or not re.fullmatch(r"[1-9][0-9]*", value["runtime_run_id"])
            or not isinstance(value.get("runtime_commit"), str)
            or not re.fullmatch(r"[0-9a-f]{40}", value["runtime_commit"])
            or type(value.get("include_relay")) is not bool):
        raise RuntimeError("malformed public launcher origin inputs")
    return value

def read_inputs(directory=None):
    directory = Path(directory) if directory is not None else Path(__file__).resolve().parent
    path = directory / "launcher-input.json"
    seal = (directory / "launcher-input.sha256").read_text().strip()
    if not re.fullmatch(r"[0-9a-f]{64}", seal) or sha(path) != seal:
        raise RuntimeError("launcher origin input seal differs")
    value = validate_inputs(json.loads(path.read_text()))
    return value, seal

def input_outputs():
    value, fingerprint = read_inputs()
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as stream:
        for key in ("runtime_run_id", "runtime_commit", "include_relay"):
            encoded = str(value[key]).lower() if key == "include_relay" else value[key]
            stream.write(key + "=" + encoded + "\n")
        stream.write("launcher_input_sha256=" + fingerprint + "\n")

def seal_inputs():
    path = Path(__file__).resolve().with_name("launcher-input.json")
    validate_inputs(json.loads(path.read_text()))
    path.with_suffix(".sha256").write_text(sha(path) + "\n")

def relative(name):
    path = PurePosixPath(name)
    if not name or path.is_absolute() or ".." in path.parts or "\\" in name or ":" in name or path.as_posix() != name:
        raise RuntimeError("unsafe artifact path")
    return Path(*path.parts)

def limits_ok(limits):
    return (isinstance(limits, dict) and limits.get("memory.max") == MEMORY and limits.get("memory.swap.max") == 0
            and limits.get("pids.max") == 512 and limits.get("cpu.max") == [200000, 100000])

def validate_receipts(build, group, manifest_sha, repository, commit, run, attempt):
    inner = group.get("inner", {})
    limits = inner.get("limits", {})
    origin = build.get("origin", {})
    if (build.get("schema") != "centeral-hosted-build-v1" or build.get("platform") != "linux"
            or build.get("status") != "success" or build.get("build_exit_code") != 0
            or build.get("source_before") != build.get("source_after")
            or build.get("source_before", {}).get("manifest_sha256") != manifest_sha
            or origin.get("kind") != "github-actions" or origin.get("repository") != repository
            or origin.get("snapshot_commit") != commit or str(origin.get("run_id")) != str(run)
            or str(origin.get("run_attempt")) != str(attempt)
            or group.get("status") != "success" or group.get("systemd_run_exit_code") != 0
            or inner.get("status") != "success" or inner.get("command_exit_code") != 0
            or inner.get("resource_failures") != {} or not limits_ok(limits)
            or inner.get("limits_after") != limits):
        raise RuntimeError("missing exact-origin successful source/build/hard-limit evidence")
    workers = [row for row in build.get("artifacts", [])
               if row.get("project") == "centeral" and row.get("kind") == "namespace-worker-executable"]
    if len(workers) != 1 or workers[0].get("path") != WORKER:
        raise RuntimeError("one exact namespace worker receipt required")
    item = workers[0]
    if not re.fullmatch(r"[0-9a-f]{64}", item.get("sha256", "")) or not isinstance(item.get("bytes"), int) or item["bytes"] <= 0:
        raise RuntimeError("malformed worker identity")
    return item

def extract_archive(archive, digest, output):
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest) or sha(archive) != digest[7:]:
        raise RuntimeError("GitHub ZIP digest mismatch or unavailable")
    output = Path(output)
    output.mkdir()
    seen = set()
    total = 0
    with zipfile.ZipFile(archive) as zipped:
        entries = [entry for entry in zipped.infolist() if not entry.is_dir()]
        if len(entries) != 1 or entries[0].filename != "qualification-linux.tar.gz" or entries[0].file_size > 2 * 1024 ** 3:
            raise RuntimeError("expected one bounded Linux qualification tarball")
        mode = entries[0].external_attr >> 16
        if stat.S_IFMT(mode) not in (0, stat.S_IFREG):
            raise RuntimeError("non-regular ZIP member")
        with zipped.open(entries[0]) as stream, tarfile.open(fileobj=stream, mode="r|gz") as tar:
            for member in tar:
                path = relative(member.name.rstrip("/"))
                key = path.as_posix().casefold()
                if key in seen or len(seen) >= 10000:
                    raise RuntimeError("duplicate/colliding or excessive tar members")
                seen.add(key)
                if member.isdir():
                    continue
                if not member.isfile() or member.size < 0:
                    raise RuntimeError("non-regular tar member")
                total += member.size
                if total > 2 * 1024 ** 3:
                    raise RuntimeError("artifact extraction exceeds bounds")
                if path.as_posix() != "source-snapshot.json" and not path.as_posix().startswith("build/evidence/linux/"):
                    raise RuntimeError("unexpected Linux artifact member")
                if path.as_posix() not in IMPORTED_FILES:
                    continue
                target = output / path
                target.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(member) as source, target.open("xb") as destination:
                    shutil.copyfileobj(source, destination, 1024 * 1024)

def root_paths():
    workspace = Path(os.environ["GITHUB_WORKSPACE"]).resolve()
    candidate = workspace / "candidate"
    out = candidate / "build/network"
    out.mkdir(parents=True, exist_ok=True)
    return candidate, out

def verify_source(candidate, manifest_sha=None):
    path = candidate / ".ci/runtime/verify_runtime_snapshot.py"
    spec = importlib.util.spec_from_file_location("frozen_runtime_verifier", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.verify(candidate, manifest_sha)

def api(repository, endpoint):
    return json.loads(subprocess.check_output(["gh", "api", "repos/" + repository + endpoint], timeout=45))

def import_worker():
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_OS") != "Linux":
        raise RuntimeError("hosted Linux only")
    candidate, out = root_paths()
    inputs, input_sha = read_inputs()
    commit = inputs["runtime_commit"]
    run = inputs["runtime_run_id"]
    repository = os.environ["GITHUB_REPOSITORY"]
    if not re.fullmatch(r"[0-9a-f]{40}", commit) or not re.fullmatch(r"[1-9][0-9]*", run):
        raise RuntimeError("exact build run and forty-character commit required")
    if subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=candidate, text=True).strip() != commit:
        raise RuntimeError("checked-out candidate differs from selected build")
    source = verify_source(candidate)
    metadata = api(repository, "/actions/runs/" + run)
    if metadata.get("head_sha") != commit or metadata.get("path") != ".github/workflows/runtime-build.yml":
        raise RuntimeError("unexpected source build run")
    attempt = metadata["run_attempt"]
    jobs = api(repository, "/actions/runs/" + run + "/attempts/" + str(attempt) + "/jobs?per_page=100")["jobs"]
    linux = [job for job in jobs if job["name"] == "qualify (linux)"]
    if len(linux) != 1 or linux[0].get("conclusion") != "success":
        raise RuntimeError("selected Linux build job has not passed")
    matches = [item for item in api(repository, "/actions/runs/" + run + "/artifacts?per_page=100")["artifacts"]
               if item.get("name") == "qualification-linux-" + commit and not item.get("expired")]
    if len(matches) != 1:
        raise RuntimeError("one unexpired exact Linux artifact required")
    artifact = matches[0]
    if not isinstance(artifact.get("size_in_bytes"), int) or not 0 < artifact["size_in_bytes"] <= 2 * 1024 ** 3:
        raise RuntimeError("GitHub artifact ZIP exceeds expected download bounds")
    origin = artifact.get("workflow_run", {})
    if origin.get("id") != int(run) or origin.get("head_sha") != commit:
        raise RuntimeError("GitHub artifact origin differs")
    archive = out / "runtime-artifact.zip"
    with archive.open("xb") as stream:
        subprocess.run(["gh", "api", "repos/" + repository + "/actions/artifacts/" + str(artifact["id"]) + "/zip"],
                       stdout=stream, check=True, timeout=300)
    imported = out / "imported"
    extract_archive(archive, artifact.get("digest", ""), imported)
    if (imported / "source-snapshot.json").read_bytes() != (candidate / "source-snapshot.json").read_bytes():
        raise RuntimeError("worker source manifest differs from checked-out source")
    evidence = imported / "build/evidence/linux"
    build = json.loads((evidence / "hosted-build-receipt.json").read_text())
    group = json.loads((evidence / "hosted-cgroup-receipt.json").read_text())
    item = validate_receipts(build, group, source["manifest_sha256"], repository, commit, run, attempt)
    worker = imported / relative(item["path"])
    if worker.stat().st_size != item["bytes"] or sha(worker) != item["sha256"]:
        raise RuntimeError("worker differs from authenticated successful build receipt")
    destination = out / "worker"
    shutil.copyfile(worker, destination)
    destination.chmod(0o755)
    write(out / "import-receipt.json", {"status": "success", "repository": repository,
          "launcher_input_sha256": input_sha, "launcher_inputs": inputs,
          "runtime_run_id": run, "runtime_run_attempt": attempt, "runtime_commit": commit,
          "runtime_run_status": metadata["status"], "runtime_run_conclusion": metadata.get("conclusion"),
          "linux_job_id": linux[0]["id"], "artifact_id": artifact["id"], "archive_sha256": sha(archive),
          "source": source, "worker": {"path": "build/network/worker", "sha256": item["sha256"], "bytes": item["bytes"]}})
    from public_resume import acquire_public_passes
    acquire_public_passes(candidate, out, sys.modules[__name__])

def logged(out, name, argv, cwd, env=None, timeout=1800):
    log = out / (name + ".log")
    record = {"argv": list(map(str, argv)), "started_unix": time.time(), "status": "failed"}
    fatal = None
    process = None
    record["exit_code"] = None
    try:
        with log.open("xb") as stream:
            process = subprocess.Popen(argv, cwd=cwd, env=env, stdout=stream, stderr=subprocess.STDOUT)
            try:
                record["exit_code"] = process.wait(timeout=timeout)
            except Exception as error:
                record["timeout"] = isinstance(error, subprocess.TimeoutExpired)
                record["wait_error"] = type(error).__name__ + ": " + str(error)
                fatal = (LaunchTimeout(name + " timed out; stop the owned cgroup before any next mode")
                         if record["timeout"] else FatalLaunchError(name + " wait failed; stop the owned cgroup"))
                try:
                    process.kill()
                    record["exit_code"] = process.wait(timeout=15)
                except Exception as cleanup:
                    record["cleanup_error"] = type(cleanup).__name__ + ": " + str(cleanup)
                    record["exit_code"] = process.returncode
    except Exception as error:
        record["launch_error"] = type(error).__name__ + ": " + str(error)
        if process is not None and record["exit_code"] is None and fatal is None:
            fatal = FatalLaunchError(name + " launch cleanup incomplete; stop the owned cgroup")
    record["finished_unix"] = time.time()
    evidence_errors = []
    try:
        write(out / (name + ".child-exit.json"), dict(record))
    except Exception as error:
        evidence_errors.append("raw child receipt: " + str(error))
    try:
        record["log_sha256"] = sha(log)
    except Exception as error:
        evidence_errors.append("log hash: " + str(error))
    record["status"] = ("success" if record["exit_code"] == 0 and fatal is None
                        and "launch_error" not in record and not evidence_errors else "failed")
    if record["exit_code"] == 75:
        record["classification"] = "host-contamination"
    if evidence_errors:
        record["evidence_errors"] = evidence_errors
    try:
        write(out / (name + ".json"), record)
    except Exception as error:
        evidence_errors.append("final command receipt: " + str(error))
    if fatal is not None:
        raise fatal
    if record["status"] != "success" or evidence_errors:
        raise RuntimeError(name + " failed; see " + str(log))
    return record

def namespace_argv(receipt, diagnose_original=False):
    command = [sys.executable, str(Path(__file__).with_name("mapped_namespace.py")), "--receipt", str(receipt)]
    return command + (["--diagnose-original"] if diagnose_original else []) + ["--"]

def mapped_logged(out, name, argv, cwd, env, receipt, timeout=1800):
    error = None
    result = None
    try:
        result = logged(out, name, argv, cwd, env, timeout)
    except FatalLaunchError:
        raise
    except Exception as failure:
        error = failure
    try:
        mapped = json.loads(Path(receipt).read_text())
        raw = json.loads((out / (name + ".child-exit.json")).read_text())
        if (mapped.get("cleanup_error") or mapped.get("exit_code") == 125
                or mapped.get("execution_admitted") is not True
                or mapped.get("observed_child_exit_code") is None
                or mapped.get("exit_code") != raw.get("exit_code")):
            raise RuntimeError("namespace admission, cleanup, or real child exit was not proven")
    except Exception as failure:
        raise FatalLaunchError("private namespace launch failed closed: " + str(failure)) from error
    if error is not None:
        raise error
    return result

def validate_worker_listing(text):
    lines = text.splitlines()
    required = ["net::qualification_worker::namespace_peer"] + [item[1] for item in PUBLIC_TESTS]
    if any(lines.count(name + ": test") != 1 for name in required):
        raise RuntimeError("worker inventory lacks exactly one of each required test")
    return required

def validate_public_test_output(text, name):
    lines = text.splitlines()
    summaries = [line for line in lines if line.startswith("test result:")]
    if (lines.count("running 1 test") != 1 or lines.count("test " + name + " ... ok") != 1
            or len(summaries) != 1 or not re.fullmatch(
                r"test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out; finished in [0-9.]+s",
                summaries[0])):
        raise RuntimeError("missing exact one-test successful completion: " + name)
    return {"test": name, "passed": 1, "failed": 0, "ignored": 0, "summary": summaries[0]}

def public_identity(candidate, worker, source, imported_worker, host):
    observed = {"source": verify_source(candidate, source["manifest_sha256"]),
                "worker": {"sha256": sha(worker), "bytes": worker.stat().st_size},
                "namespaces": {key: os.readlink("/proc/self/ns/" + name)
                               for key, name in (("netns", "net"), ("mountns", "mnt"))}}
    if (observed["source"] != source or observed["worker"]["sha256"] != imported_worker["sha256"]
            or observed["worker"]["bytes"] != imported_worker["bytes"] or observed["namespaces"] != host):
        raise FatalLaunchError("public test source, worker, or hosted namespace identity changed")
    return observed

def public_tests(candidate, out, worker, env, source, imported_worker, host, record):
    record["public_tests"] = []
    for slug, name, deadline in PUBLIC_TESTS:
        entry = {"test": name, "status": "failed", "deadline_seconds": deadline,
                 "uses_public_hyperdht": True, "same_host_peers": True,
                 "manual_service_connected_callback": slug == "public-service-kv-tcp",
                 "physical_network_proof": False, "lifecycle_matrix_proof": False}
        fatal = None
        try:
            entry["before"] = public_identity(candidate, worker, source, imported_worker, host)
            tmp = out / "public-tests" / slug / "tmp"
            tmp.mkdir(parents=True)
            command = [str(worker), "--exact", "--ignored", "--test-threads=1", "--format=pretty", "--color=never", name]
            entry["command"] = logged(out, slug, command, candidate,
                                      {**env, "TMPDIR": str(tmp)}, timeout=deadline)
            entry["completion"] = validate_public_test_output((out / (slug + ".log")).read_text(), name)
            entry["status"] = "success"
        except Exception as error:
            entry["error"] = type(error).__name__ + ": " + str(error)
            if isinstance(error, FatalLaunchError):
                fatal = error
        finally:
            try:
                entry["after"] = public_identity(candidate, worker, source, imported_worker, host)
                if entry.get("before") != entry["after"]:
                    raise FatalLaunchError("public test before/after identity differs")
            except Exception as error:
                entry["status"] = "failed"
                entry["identity_error"] = type(error).__name__ + ": " + str(error)
                fatal = fatal or FatalLaunchError(entry["identity_error"])
            record["public_tests"].append(entry)
            write(out / "network-result.json", record)
        if fatal is not None:
            raise fatal

def validate_matrix(path, mode, upgrade=False):
    rows = json.loads(Path(path).read_text())
    expected = {"cross-network-account-connection", "relay-to-direct-upgrade"} if upgrade else CASES
    names = [row.get("case") for row in rows]
    if len(names) != len(expected) or set(names) != expected or any(row.get("passed") is not True for row in rows):
        raise RuntimeError("incomplete or failed network matrix: " + mode)
    logs = [log for log in Path(path).parent.glob("*.log")
            if re.fullmatch(r"(?:[ab](?:-restart-[0-9]+)?|bootstrap[1-4])\.log", log.name)]
    if not {"a.log", "b.log", "bootstrap1.log", "bootstrap2.log", "bootstrap3.log", "bootstrap4.log"}.issubset({log.name for log in logs}):
        raise RuntimeError("missing owned worker logs")
    for log in logs:
        text = log.read_text(errors="replace")
        if '"complete":true' not in text or "test result: ok. 1 passed;" not in text:
            raise RuntimeError("owned worker lacks clean completion: " + log.name)
    return {"cases": sorted(expected), "completed_worker_logs": len(logs)}

def qualify():
    candidate, out = root_paths()
    launcher = Path(__file__).resolve().parent
    tools = launcher / "tools"
    imported = json.loads((out / "import-receipt.json").read_text())
    inputs, input_sha = read_inputs()
    if inputs != imported["launcher_inputs"] or input_sha != imported["launcher_input_sha256"]:
        raise RuntimeError("launcher origin inputs changed after worker acquisition")
    before = verify_source(candidate, imported["source"]["manifest_sha256"])
    worker = out / "worker"
    if sha(worker) != imported["worker"]["sha256"] or worker.stat().st_size != imported["worker"]["bytes"]:
        raise RuntimeError("imported worker changed")
    record = {"status": "failed", "source_before": before, "modes": [], "physical_network_proof": False,
              "app_ui_proof": False, "emulated_network_modes": True, "public_hyperdht_tests": True,
              "started_unix": time.time()}
    record["origin"] = {"kind": "github-actions", "repository": os.environ["GITHUB_REPOSITORY"],
                        "launcher_commit": os.environ["GITHUB_SHA"], "run_id": os.environ["GITHUB_RUN_ID"],
                        "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"]}
    helper_paths = list(launcher.glob("*.py")) + list(tools.glob("*")) + [launcher / name for name in
                    ("launcher-input.json", "launcher-input.sha256", "public-pass-origin.json", "public-pass-origin.sha256")]
    record["launcher_before"] = {str(path.relative_to(launcher)): sha(path) for path in helper_paths if path.is_file()}
    record["launcher_commit"] = os.environ["GITHUB_SHA"]
    write(out / "network-result.json", record)
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1", "PATH": str(tools) + os.pathsep + os.environ["PATH"]}
    include_relay = inputs["include_relay"]
    try:
        logged(out, "worker-inventory", [str(worker), "--list", "--format=pretty"], candidate, env, 30)
        record["required_worker_tests"] = validate_worker_listing((out / "worker-inventory.log").read_text())
        host = {"netns": os.readlink("/proc/self/ns/net"), "mountns": os.readlink("/proc/self/ns/mnt")}
        from public_resume import import_public_passes
        record["public_tests"], record["public_pass_reuse"] = import_public_passes(candidate, out, imported, sys.modules[__name__])
        record["public_tests_execution"] = "reused_authenticated_prior_run"
        write(out / "network-result.json", record)
        preflight = out / "preflight"
        preflight.mkdir()
        access_receipt = out / "namespace-preflight-access.json"
        mapped_logged(out, "capability-preflight", namespace_argv(access_receipt, True) + [sys.executable, str(launcher / "namespace_preflight.py"), str(preflight), json.dumps(host)], candidate, env, access_receipt, 60)
        if include_relay:
            node = shutil.which("node")
            if subprocess.check_output([node, "--version"], text=True).strip() != "v24.9.0":
                raise RuntimeError("pinned real Node 24.9.0 required")
            dependencies = out / "node"
            dependencies.mkdir()
            oracle = candidate / "centeral/crates/peeroxide/tests/node"
            for name in ("package.json", "package-lock.json"):
                shutil.copyfile(oracle / name, dependencies / name)
            logged(out, "relay-dependencies", ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], dependencies, env, 600)
            if sha(dependencies / "package-lock.json") != sha(oracle / "package-lock.json"):
                raise RuntimeError("relay dependency acquisition changed the pinned lock")
            env["NODE_PATH"] = str(dependencies / "node_modules")
            env["HOLEPUNCH_NODE"] = node
            logged(out, "relay-native-prerequisites", [node, "-e", "for(const name of ['hyperdht','blind-relay','b4a','udx-native']) require(name); if(process.release.name!=='node'||process.versions.bun) throw Error('real Node required')"], candidate, env, 30)
            native = [{"path": str(path.relative_to(dependencies)), "sha256": sha(path), "bytes": path.stat().st_size}
                      for path in sorted(dependencies.rglob("*.node")) if path.is_file()]
            if not native:
                raise RuntimeError("pinned relay packages did not supply native prebuilds")
            record["relay_dependencies"] = {"node_version": "v24.9.0", "package_lock_sha256": sha(dependencies / "package-lock.json"),
                                            "install_scripts": False, "native_prebuilds": native}
        for mode in ["routed", "cone", "nat"] + (["relay", "relay-upgrade"] if include_relay else []):
            mode_record = {"mode": mode, "status": "failed"}
            folder = candidate / "centeral/.tmp/quality-20261006/hosted-network" / mode
            folder.mkdir(parents=True)
            shutil.copyfile(worker, folder / "worker")
            (folder / "worker").chmod(0o755)
            (folder / "worker-path.txt").write_text(str(folder / "worker") + "\n")
            (folder / "tmp").mkdir()
            actual_mode = "relay" if mode == "relay-upgrade" else mode
            mode_env = {**env, "CENTERAL_QA_DIR": str(folder), "CENTERAL_QA_RUN": "matrix",
                        "CENTERAL_QA_MODE": actual_mode, "CENTERAL_QA_HOST_NETNS": host["netns"],
                        "TMPDIR": str(folder / "tmp"), "CENTERAL_QA_FILE_TIMEOUT": "120"}
            if actual_mode == "relay":
                mode_env["CENTERAL_QA_FORCE_RELAY"] = "1" if mode == "relay" else "0"
                mode_env["CENTERAL_QA_RELAY_CONE"] = "1"
                if mode == "relay-upgrade":
                    mode_env["CENTERAL_QA_UPGRADE"] = "1"
                    mode_env["CENTERAL_QA_CASES"] = "relay-to-direct-upgrade"
            try:
                command = [sys.executable, str(tools / "guarded-run"), "--abort-on-busy", "--quiet-for", "5", "--interval", "0.1", "--poll", "0.1", "--threshold", "0.25", "--"]
                access_receipt = out / ("namespace-" + mode + "-access.json")
                command += namespace_argv(access_receipt) + ["bash", str(candidate / "centeral/scripts/qualify-network.sh"), "--inside"]
                mapped_logged(out, "matrix-" + mode, command, candidate / "centeral", mode_env, access_receipt)
                mode_record.update(validate_matrix(folder / "matrix/results.json", actual_mode, mode == "relay-upgrade"))
                mode_record["status"] = "success"
            except Exception as error:
                mode_record["error"] = str(error)
                receipt_path = out / ("matrix-" + mode + ".json")
                if receipt_path.is_file() and json.loads(receipt_path.read_text()).get("classification") == "host-contamination":
                    mode_record["status"] = "contaminated"
                    record["classification"] = "host-contamination"
                if isinstance(error, FatalLaunchError):
                    raise
            finally:
                # Keep private state in place; the bounded post-stop collector exports selected evidence.
                record["modes"].append(mode_record)
                write(out / "network-result.json", record)
        passed = (len(record["public_tests"]) == len(PUBLIC_TESTS)
                  and all(row["status"] == "success" for row in record["public_tests"] + record["modes"]))
        record["status"] = "success" if passed else "failed"
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
    finally:
        try:
            record["source_after"] = verify_source(candidate, before["manifest_sha256"])
            record["launcher_after"] = {str(path.relative_to(launcher)): sha(path) for path in helper_paths if path.is_file()}
            if (sha(worker) != imported["worker"]["sha256"] or record["source_after"] != before
                    or record["launcher_after"] != record["launcher_before"]):
                raise RuntimeError("source, worker, or launcher changed during qualification")
        except Exception as error:
            record["source_guard_error"] = str(error)
            record["status"] = "failed"
        record["finished_unix"] = time.time()
        write(out / "network-result.json", record)
    return 0 if record["status"] == "success" else (75 if record.get("classification") == "host-contamination" else 1)

if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.argv[1] not in {"import", "qualify", "inputs", "seal-inputs"}:
        raise SystemExit("usage: network_qualify.py import|qualify|inputs|seal-inputs")
    if sys.argv[1] == "import":
        import_worker()
    elif sys.argv[1] == "qualify":
        raise SystemExit(qualify())
    elif sys.argv[1] == "inputs":
        input_outputs()
    else:
        seal_inputs()
