#!/usr/bin/env python3
"""Reuse two pinned public test passes; never execute a worker or retry a test."""
import ast
import copy
import hashlib
import json
import math
import os
from pathlib import Path, PurePosixPath
import re
import selectors
import stat
import subprocess
import time
import zipfile

MAX_ARCHIVE = 128 * 1024 ** 2
MAX_MEMBER = 1024 ** 2
SEMANTICS = ("PUBLIC_TESTS", "public_tests", "public_identity", "validate_public_test_output", "logged", "limits_ok")
FIXED_MEMBERS = {
    "network-result.json", "network-cgroup-result.json", "network-cgroup-start.json",
    "hosted-network-cgroup-receipt.json", "hosted-network-cgroup-start.json",
    "host-network-before.json", "host-network-after.json", "import-receipt.json",
    "imported/source-snapshot.json",
}
TEST_MEMBERS = {slug + suffix for slug in ("public-encrypted-frames", "public-service-kv-tcp")
                for suffix in (".json", ".child-exit.json", ".log")}
MEMBERS = FIXED_MEMBERS | TEST_MEMBERS


def require(condition, message):
    if not condition:
        raise RuntimeError("public-pass reuse: " + message)


def semantics(path):
    text = Path(path).read_text()
    lines = text.splitlines(keepends=True)
    found = {}
    for node in ast.parse(text).body:
        names = ([node.name] if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) else
                 [target.id for target in node.targets if isinstance(target, ast.Name)] if isinstance(node, ast.Assign) else [])
        for name in names:
            if name in SEMANTICS:
                require(name not in found, "duplicate public helper definition")
                found[name] = hashlib.sha256("".join(lines[node.lineno - 1:node.end_lineno]).encode()).hexdigest()
    require(set(found) == set(SEMANTICS), "missing public helper definitions")
    return found


def read_origin(module):
    directory = Path(__file__).resolve().parent
    path = directory / "public-pass-origin.json"
    seal = (directory / "public-pass-origin.sha256").read_text().strip()
    require(re.fullmatch(r"[0-9a-f]{64}", seal) and module.sha(path) == seal, "origin seal differs")
    value = json.loads(path.read_text())
    require(value.get("schema") == "centeral-public-pass-origin-v1", "unknown origin schema")
    require(value.get("repository") == "SmallThingz/centeral", "unexpected origin repository")
    require(value["helper_hashes"]["network_qualify.py"] ==
            "f79414033e6a9555e0f507330f4ddb5a532a274d4d663ac1a47e21338dcdaad1", "unreviewed prior helper")
    return value, seal


def validate_metadata(origin, run, artifact):
    require(run.get("id") == origin["run_id"] and run.get("run_attempt") == origin["run_attempt"]
            and run.get("head_sha") == origin["launcher_commit"]
            and run.get("path") == ".github/workflows/network-build.yml"
            and run.get("status") == "completed" and run.get("conclusion") == "failure"
            and run.get("repository", {}).get("full_name") == origin["repository"], "prior run metadata differs")
    require(artifact.get("id") == origin["artifact_id"] and artifact.get("name") == origin["artifact_name"]
            and artifact.get("size_in_bytes") == origin["archive_bytes"]
            and type(artifact.get("size_in_bytes")) is int and 0 < artifact["size_in_bytes"] <= MAX_ARCHIVE
            and artifact.get("digest") == "sha256:" + origin["archive_sha256"]
            and artifact.get("expired") is False
            and artifact.get("workflow_run", {}).get("id") == origin["run_id"]
            and artifact.get("workflow_run", {}).get("head_sha") == origin["launcher_commit"], "prior artifact metadata differs")


def extract_selected(archive, destination, origin, module):
    archive, destination = Path(archive), Path(destination)
    require(archive.stat().st_size == origin["archive_bytes"] <= MAX_ARCHIVE
            and module.sha(archive) == origin["archive_sha256"], "prior ZIP identity differs")
    destination.mkdir()
    seen, selected, total = set(), set(), 0
    with zipfile.ZipFile(archive) as zipped:
        require(len(zipped.infolist()) <= 1000, "too many ZIP entries")
        for item in zipped.infolist():
            name = item.filename.rstrip("/") if item.is_dir() else item.filename
            path = PurePosixPath(name)
            require(bool(name) and not path.is_absolute() and ".." not in path.parts
                    and "\\" not in name and ":" not in name and path.as_posix() == name,
                    "unsafe ZIP path")
            require(name.casefold() not in seen, "duplicate or case-colliding ZIP path")
            seen.add(name.casefold())
            kind = stat.S_IFMT(item.external_attr >> 16)
            require(kind in ((0, stat.S_IFDIR) if item.is_dir() else (0, stat.S_IFREG)), "nonregular ZIP member")
            require(not item.flag_bits & 1 and item.file_size >= 0, "encrypted or malformed ZIP member")
            total += item.file_size
            require(total <= MAX_ARCHIVE, "ZIP expansion exceeds limit")
            if name not in MEMBERS:
                continue
            require(not item.is_dir() and item.file_size <= MAX_MEMBER, "selected evidence exceeds limit")
            target = destination / Path(*path.parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            with zipped.open(item) as stream, target.open("xb") as output:
                raw = stream.read(MAX_MEMBER + 1)
                require(len(raw) == item.file_size <= MAX_MEMBER and not stream.read(1), "ZIP member size differs")
                output.write(raw)
            selected.add(name)
        require(selected == MEMBERS, "missing selected evidence")
        worker = zipped.getinfo("worker")
        require(worker.file_size == origin["worker"]["bytes"], "prior worker size differs")
        with zipped.open(worker) as stream:
            require(hashlib.file_digest(stream, "sha256").hexdigest() == origin["worker"]["sha256"], "prior worker bytes differ")


def validate_evidence(directory, candidate, imported, origin, module):
    directory, candidate = Path(directory), Path(candidate)
    load = lambda name: json.loads((directory / name).read_text())
    prior_import = load("import-receipt.json")
    require(prior_import == origin["runtime_import"], "prior runtime import differs")
    keys = ("repository", "runtime_run_id", "runtime_run_attempt", "runtime_commit", "linux_job_id",
            "artifact_id", "archive_sha256", "source", "worker")
    require(imported.get("status") == "success" and all(imported.get(key) == prior_import[key] for key in keys),
            "current authenticated runtime differs from prior public-test runtime")
    source = imported["source"]
    require(source == origin["source"] and module.verify_source(candidate, source["manifest_sha256"]) == source,
            "current full source identity differs")
    require((directory / "imported/source-snapshot.json").read_bytes() == (candidate / "source-snapshot.json").read_bytes(),
            "full source manifest bytes differ")
    worker = candidate / imported["worker"]["path"]
    require(worker.stat().st_size == origin["worker"]["bytes"] and module.sha(worker) == origin["worker"]["sha256"],
            "current authenticated worker changed")
    require(semantics(module.__file__) == origin["public_semantics"], "public helper semantics changed")
    result, group = load("network-result.json"), load("network-cgroup-result.json")
    expected_origin = {"kind": "github-actions", "repository": origin["repository"],
                       "launcher_commit": origin["launcher_commit"], "run_id": str(origin["run_id"]),
                       "run_attempt": str(origin["run_attempt"])}
    require(result.get("origin") == expected_origin and result.get("launcher_commit") == origin["launcher_commit"],
            "prior result origin differs")
    require(result.get("source_before") == source == result.get("source_after")
            and result.get("launcher_before") == origin["helper_hashes"] == result.get("launcher_after")
            and "source_guard_error" not in result, "prior source or helper guard differs")
    require(result.get("status") == "failed" and result.get("modes") == []
            and result.get("error") == origin["prior_error"] and result.get("physical_network_proof") is False
            and result.get("app_ui_proof") is False, "prior private failure scope differs")
    outer, start = load("hosted-network-cgroup-receipt.json"), load("network-cgroup-start.json")
    outer_start = load("hosted-network-cgroup-start.json")
    require(outer.get("inner") == group and outer.get("status") == "failed"
            and outer.get("systemd_run_exit_code") == 1 and group.get("command_exit_code") == 1
            and group.get("exit_code") == 1 and group.get("status") == "failed"
            and group.get("resource_failures") == {} and group.get("host_network_unchanged") is True
            and module.limits_ok(group.get("limits")) and group.get("limits_after") == group["limits"]
            and start.get("limits") == group["limits"] and start.get("before") == group.get("before")
            and outer.get("properties_requested") == origin["properties_requested"] == outer_start.get("properties_requested")
            and outer.get("unit") == group.get("unit") == start.get("unit") == outer_start.get("unit"),
            "prior cgroup admission or completion differs")
    for stage in ("before", "after"):
        counters = group[stage]
        require(all(type(counters.get("memory.events", {}).get(key)) is int
                    and counters["memory.events"][key] == 0 for key in ("max", "oom", "oom_kill", "oom_group_kill"))
                and counters.get("pids.events", {}).get("max") == 0
                and type(counters.get("memory.peak")) is int and 0 <= counters["memory.peak"] <= module.MEMORY,
                "prior resource counters show failure or are missing")
    host = load("host-network-before.json")
    require(host == load("host-network-after.json") and set(host) == set(origin["host_keys"]), "prior host state changed")
    namespaces = {key: host[key] for key in ("mountns", "netns")}
    tests = result.get("public_tests", [])
    require(len(tests) == 2 and list(map(list, module.PUBLIC_TESTS)) == origin["public_tests"], "public test inventory differs")
    records, previous_finish = [], group["started_unix"]
    for entry, (slug, name, deadline) in zip(tests, module.PUBLIC_TESTS):
        flags = {"test": name, "status": "success", "deadline_seconds": deadline, "uses_public_hyperdht": True,
                 "same_host_peers": True, "manual_service_connected_callback": slug == "public-service-kv-tcp",
                 "physical_network_proof": False, "lifecycle_matrix_proof": False}
        require(all(entry.get(key) == value and type(entry.get(key)) is type(value) for key, value in flags.items())
                and not ({"error", "identity_error"} & entry.keys()), "prior public test did not pass in expected scope")
        identity = {"source": source, "worker": origin["worker"], "namespaces": namespaces}
        require(entry.get("before") == identity == entry.get("after"), "per-test source/worker/namespace guard differs")
        command, raw = load(slug + ".json"), load(slug + ".child-exit.json")
        expected_argv = [origin["worker_argv"], "--exact", "--ignored", "--test-threads=1", "--format=pretty", "--color=never", name]
        require(command == entry.get("command") and command.get("argv") == expected_argv
                and command.get("exit_code") == 0 and command.get("status") == "success"
                and raw == {key: value for key, value in command.items() if key not in ("log_sha256", "status")} | {"status": "failed"}
                and command.get("log_sha256") == module.sha(directory / (slug + ".log")), "command/raw exit/log evidence differs")
        started, finished = command.get("started_unix"), command.get("finished_unix")
        require(all(type(value) in (int, float) and math.isfinite(value) for value in (started, finished))
                and previous_finish <= started <= finished <= group["finished_unix"] and finished - started <= deadline,
                "public test timing/order/deadline differs")
        previous_finish = finished
        completion = module.validate_public_test_output((directory / (slug + ".log")).read_text(), name)
        require(completion == entry.get("completion"), "completion receipt differs from log")
        reused = copy.deepcopy(entry)
        reused["evidence_mode"] = "reused-authenticated-prior-pass"
        reused["reused_from"] = {key: origin[key] for key in ("repository", "run_id", "run_attempt", "launcher_commit", "artifact_id", "archive_sha256")}
        records.append(reused)
    return records


def download_zip(repository, artifact_id, output, expected_bytes):
    """Bound the owned gh stdout stream by both byte count and wall time."""
    argv = ["gh", "api", "repos/" + repository + "/actions/artifacts/" + str(artifact_id) + "/zip"]
    with Path(output).open("xb") as target, subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        deadline, size, errors = time.monotonic() + 180, 0, bytearray()
        try:
            with selectors.DefaultSelector() as ready:
                ready.register(child.stdout, selectors.EVENT_READ, "out")
                ready.register(child.stderr, selectors.EVENT_READ, "err")
                while ready.get_map():
                    require(time.monotonic() < deadline, "artifact download timed out")
                    for key, _ in ready.select(min(1, max(0, deadline - time.monotonic()))):
                        data = os.read(key.fileobj.fileno(), 64 * 1024)
                        if not data:
                            ready.unregister(key.fileobj)
                        elif key.data == "out":
                            size += len(data)
                            require(size <= expected_bytes <= MAX_ARCHIVE, "artifact download exceeded byte limit")
                            target.write(data)
                        else:
                            errors.extend(data)
                            require(len(errors) <= 64 * 1024, "artifact download stderr exceeded limit")
            require(child.wait(timeout=max(0.1, deadline - time.monotonic())) == 0 and size == expected_bytes,
                    "artifact download failed or truncated")
        except BaseException:
            child.kill()
            child.wait()
            raise


def hosted_origin(module):
    require(os.environ.get("GITHUB_ACTIONS") == "true" and os.environ.get("RUNNER_OS") == "Linux", "hosted Linux only")
    origin, seal = read_origin(module)
    require(os.environ.get("GITHUB_REPOSITORY") == origin["repository"], "current repository differs")
    return origin, seal


def bounded_json(path):
    with Path(path).open("rb") as stream:
        raw = stream.read(MAX_MEMBER + 1)
    require(0 < len(raw) <= MAX_MEMBER, "acquisition metadata exceeds bound")
    return json.loads(raw)


def acquisition_record(candidate, out, origin, seal, module):
    root = Path(out) / "reused-public"
    context = {key: os.environ.get(key) for key in
               ("GITHUB_REPOSITORY", "GITHUB_SHA", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT")}
    require(context["GITHUB_REPOSITORY"] == origin["repository"]
            and re.fullmatch(r"[0-9a-f]{40}", context["GITHUB_SHA"] or "")
            and all(re.fullmatch(r"[1-9][0-9]*", context[key] or "")
                    for key in ("GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT")), "invalid acquisition run identity")
    manifest_sha = module.sha(Path(candidate) / "source-snapshot.json")
    public_semantics = semantics(module.__file__)
    require(manifest_sha == origin["source"]["manifest_sha256"] and public_semantics == origin["public_semantics"],
            "acquisition source manifest or public semantics differs")
    return {"schema": "centeral-public-pass-acquisition-v1", "status": "success", "origin_seal_sha256": seal,
            "acquisition_origin": context, "prior_run_id": origin["run_id"], "prior_run_attempt": origin["run_attempt"],
            "artifact_id": origin["artifact_id"], "archive_bytes": origin["archive_bytes"],
            "archive_sha256": origin["archive_sha256"], "tests_executed": 0,
            "metadata_sha256": {name: module.sha(root / name) for name in ("run-metadata.json", "artifact-metadata.json")},
            "runtime_import_sha256": module.sha(Path(out) / "import-receipt.json"),
            "source_manifest_sha256": manifest_sha, "public_semantics": public_semantics}


def acquire_public_passes(candidate, out, network_module):
    """Called only from the token-bearing import step, before the root unit."""
    module = network_module
    origin, seal = hosted_origin(module)
    root = Path(out) / "reused-public"
    root.mkdir()
    run = module.api(origin["repository"], "/actions/runs/" + str(origin["run_id"]) + "/attempts/" + str(origin["run_attempt"]))
    artifact = module.api(origin["repository"], "/actions/artifacts/" + str(origin["artifact_id"]))
    validate_metadata(origin, run, artifact)
    require(all(len(json.dumps(value).encode()) <= MAX_MEMBER for value in (run, artifact)), "API metadata exceeds bound")
    module.write(root / "run-metadata.json", run)
    module.write(root / "artifact-metadata.json", artifact)
    archive = root / "artifact.zip"
    download_zip(origin["repository"], origin["artifact_id"], archive, origin["archive_bytes"])
    require(archive.stat().st_size == origin["archive_bytes"] and module.sha(archive) == origin["archive_sha256"],
            "acquired ZIP identity differs")
    receipt = acquisition_record(candidate, out, origin, seal, module)
    module.write(root / "acquisition-receipt.json", receipt)
    return receipt


def import_public_passes(candidate, out, imported_runtime, network_module):
    """Offline root-unit validation: no API, gh, worker or subprocess invocation."""
    module = network_module
    origin, seal = hosted_origin(module)
    root = Path(out) / "reused-public"
    run = bounded_json(root / "run-metadata.json")
    artifact = bounded_json(root / "artifact-metadata.json")
    validate_metadata(origin, run, artifact)
    require(bounded_json(Path(out) / "import-receipt.json") == imported_runtime, "current runtime import receipt changed")
    require(bounded_json(root / "acquisition-receipt.json") == acquisition_record(candidate, out, origin, seal, module),
            "acquisition receipt or retained metadata changed")
    archive, contents = root / "artifact.zip", root / "contents"
    extract_selected(archive, contents, origin, module)
    records = validate_evidence(contents, candidate, imported_runtime, origin, module)
    receipt = {"schema": "centeral-public-pass-reuse-v1", "status": "success", "origin": origin,
               "origin_seal_sha256": seal, "tests_reused": 2, "tests_executed": 0,
               "prior_overall_status": "failed", "private_matrix_proof": False, "physical_network_proof": False,
               "app_ui_proof": False, "complete_clean_pass": False,
               "acquisition_receipt_sha256": module.sha(root / "acquisition-receipt.json"),
               "retained_evidence": "build/network/reused-public/contents",
               "member_sha256": {name: module.sha(contents / name) for name in sorted(MEMBERS)}}
    module.write(Path(out) / "public-pass-reuse.json", receipt)
    return records, receipt
