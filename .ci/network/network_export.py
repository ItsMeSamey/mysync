#!/usr/bin/env python3
"""Export bounded public qualification evidence after the owned test unit stops."""
import hashlib
import json
import math
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import time
import uuid

import network_cgroup as group
import network_qualify as network
import evidence_projection as projection
import public_resume

MODES = ("routed", "cone", "nat", "relay", "relay-upgrade")
MAX_TOTAL = 256 * 1024 ** 2
MAX_SOURCE_TOTAL = 512 * 1024 ** 2
MAX_FILES = 512
MAX_TEXT = 16 * 1024 ** 2
MAX_ARCHIVE = 128 * 1024 ** 2
ROOT_NAMES = (
    "import-receipt.json", "network-result.json", "public-pass-reuse.json",
    "network-cgroup-start.json", "network-cgroup-result.json",
    "hosted-network-cgroup-start.json", "hosted-network-cgroup-receipt.json",
    "host-network-before.json", "host-network-after.json",
    "namespace-preflight-access.json", "preflight/capabilities.json",
    "node/package.json", "node/package-lock.json",
)
STEMS = ("worker-inventory", "capability-preflight", "relay-dependencies", "relay-native-prerequisites") + tuple("matrix-" + mode for mode in MODES)
WORKER_LOGS = tuple("bootstrap" + str(i) + ".log" for i in range(1, 5)) + (
    "a.log", "b.log", "a-restart-1.log", "b-restart-1.log", "b-restart-2.log",
)
NETWORK_TEXT = ("topology.txt", "wan-udp-headers.log", "active-outage-counters.txt",
                "handover-nat-before.txt", "handover-nat-invalidated.txt") + tuple(
    name + suffix for name in ("a", "b", "nat1", "nat2") for suffix in ("-network.txt",)
) + tuple(name + suffix for name in ("nat1", "nat2") for suffix in ("-counters.txt", "-final-counters.txt")) + (
    "outage-3-rules.txt", "outage-45-rules.txt",
)
TIMING_NAMES = tuple("file-transfer-" + phase + ".json" for phase in ("connected", "handover-file", "restart"))

def digest(raw):
    return hashlib.sha256(raw).hexdigest()

def relative(value):
    path = Path(value)
    if not value or path.is_absolute() or ".." in path.parts or str(path) != value or "\\" in value:
        raise RuntimeError("unsafe evidence path")
    return path.parts

def read_selected(anchor, name, limit):
    """Open fixed regular files through no-follow directory descriptors."""
    parts = relative(name)
    fd = None
    source = None
    try:
        fd = os.open(anchor, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
        for part in parts[:-1]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=fd)
            os.close(fd)
            fd = child
        source = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK, dir_fd=fd)
        before = os.fstat(source)
        if not stat.S_ISREG(before.st_mode) or before.st_size > limit or before.st_size < 0:
            raise RuntimeError("selected evidence is nonregular or exceeds its byte bound")
        with os.fdopen(source, "rb", closefd=False) as stream:
            raw = stream.read(limit + 1)
        after = os.fstat(source)
        fields = ("st_dev", "st_ino", "st_size", "st_mtime_ns", "st_ctime_ns")
        if len(raw) != before.st_size or len(raw) > limit or any(getattr(before, key) != getattr(after, key) for key in fields):
            raise RuntimeError("selected evidence changed during collection")
        return raw
    except FileNotFoundError:
        return None
    finally:
        if source is not None:
            os.close(source)
        if fd is not None:
            os.close(fd)

def write_owned(anchor, name, raw, uid, gid):
    """Only exclusive new export objects receive runner ownership."""
    parts = relative(name)
    fd = os.open(anchor, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        for part in parts[:-1]:
            try:
                os.mkdir(part, mode=0o700, dir_fd=fd)
                created = True
            except FileExistsError:
                created = False
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=fd)
            if created:
                os.fchown(child, uid, gid)
            info = os.fstat(child)
            if info.st_uid != uid or info.st_gid != gid or stat.S_IMODE(info.st_mode) != 0o700:
                os.close(child)
                raise RuntimeError("export directory ownership or mode differs")
            os.close(fd)
            fd = child
        target = os.open(parts[-1], os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600, dir_fd=fd)
        try:
            os.fchown(target, uid, gid)
            with os.fdopen(target, "wb", closefd=False) as stream:
                stream.write(raw)
                stream.flush()
            os.fsync(target)
        finally:
            os.close(target)
    finally:
        os.close(fd)

def write_record(anchor, name, record, uid, gid):
    write_owned(anchor, name, (json.dumps(record, indent=2, sort_keys=True, allow_nan=False) + "\n").encode(), uid, gid)

def validate_quiescence(unit, properties, populated):
    if not re.fullmatch(r"centeral-network-[0-9a-f]{32}\.service", unit):
        raise RuntimeError("unexpected prior qualification unit")
    if properties.get("ActiveState") not in ("inactive", "failed") or populated not in (None, 0):
        raise RuntimeError("prior qualification unit has not fully stopped")

def prior_unit_state(candidate):
    raw = read_selected(candidate, "build/network/hosted-network-cgroup-start.json", MAX_TEXT)
    if raw is None:
        return {"prior_unit_record": "absent; no successful qualification admission asserted"}
    unit = json.loads(raw)["unit"]
    if not re.fullmatch(r"centeral-network-[0-9a-f]{32}\.service", unit):
        raise RuntimeError("unexpected prior qualification unit")
    observed = subprocess.run(["systemctl", "show", unit, "--property=LoadState", "--property=ActiveState",
                               "--property=SubState", "--property=ControlGroup"], capture_output=True, text=True, timeout=10)
    properties = dict(line.split("=", 1) for line in observed.stdout.splitlines() if "=" in line)
    if observed.returncode != 0 and not (observed.returncode == 1 and properties.get("LoadState") == "not-found"
                                        and properties.get("ActiveState") == "inactive"
                                        and properties.get("SubState") == "dead" and not properties.get("ControlGroup")):
        raise RuntimeError("prior qualification unit observation failed")
    control = properties.get("ControlGroup", "")
    populated = None
    if control:
        path = Path("/sys/fs/cgroup") / control.lstrip("/")
        if path.name != unit or ".." in Path(control).parts:
            raise RuntimeError("unexpected prior qualification cgroup path")
        try:
            events = dict(line.split() for line in (path / "cgroup.events").read_text().splitlines())
            populated = int(events["populated"])
        except FileNotFoundError:
            populated = None
    validate_quiescence(unit, properties, populated)
    return {"unit": unit, "properties": properties, "populated": populated, "systemctl_exit_code": observed.returncode}

def selected_files():
    for name in ROOT_NAMES:
        yield "root", name, name, "original", MAX_TEXT
    for stem in STEMS:
        for suffix in (".json", ".child-exit.json", ".log"):
            name = stem + suffix
            kind = "guard-projection" if stem.startswith("matrix-") and suffix == ".log" else "original"
            yield "root", name, name + (".projection.json" if kind != "original" else ""), kind, MAX_TEXT
    for mode in MODES:
        name = "namespace-" + mode + "-access.json"
        yield "root", name, name, "original", MAX_TEXT
    for name in sorted(network.IMPORTED_FILES):
        if name != network.WORKER:
            yield "root", "imported/" + name, "imported/" + name, "original", MAX_TEXT
    for name in ("runtime-artifact.zip", "worker", "imported/" + network.WORKER, "reused-public/artifact.zip"):
        yield "root", name, name, "verified-binary", MAX_ARCHIVE
    for name in ("run-metadata.json", "artifact-metadata.json", "acquisition-receipt.json"):
        yield "root", "reused-public/" + name, "reused-public/" + name, "original", MAX_TEXT
    for name in sorted(public_resume.MEMBERS):
        yield "root", "reused-public/contents/" + name, "reused-public/contents/" + name, "original", MAX_TEXT
    for mode in MODES:
        prefix = "topologies/" + mode + "/matrix/"
        yield mode, "results.json", prefix + "results.json.projection.json", "results-projection", MAX_TEXT
        for name in WORKER_LOGS:
            yield mode, name, prefix + name + ".projection.json", "worker-projection", MAX_TEXT
        for name in NETWORK_TEXT:
            yield mode, name, prefix + name, "original", MAX_TEXT
        for name in TIMING_NAMES:
            yield mode, name, prefix + name, "timing-original", MAX_TEXT

def validate_timing(raw):
    def unique(pairs):
        value = {}
        for key, item in pairs:
            if key in value:
                raise RuntimeError("duplicate timing field")
            value[key] = item
        return value
    value = json.loads(raw, object_pairs_hook=unique)
    if not isinstance(value, dict) or set(value) != {"file_put_seconds", "visibility_seconds_after_put", "total_seconds"}:
        raise RuntimeError("unexpected timing schema")
    if any(type(item) not in (int, float) or not math.isfinite(item) or item < 0 for item in value.values()):
        raise RuntimeError("invalid timing observation")

def collect(candidate, output, uid, gid):
    record = {"schema": "centeral-network-evidence-export-v1", "status": "failed", "qualification_success_claim": False,
              "files": [], "missing": [], "errors": [], "excluded": [
                  "all fixture configuration seeds and endpoint tokens", "all data/state/database/payload directories",
                  "scratch, private proc mounts and node_modules", "raw private worker/guard logs and arbitrary Debug records",
                  "generic SDK replies/session payloads and optional unprojected status/relay logs"],
              "projection_contract": "Original receipts retain original-source log hashes; projections bind those hashes and cannot establish a pass alone."}
    imported_raw = read_selected(candidate, "build/network/import-receipt.json", MAX_TEXT)
    imported = json.loads(imported_raw) if imported_raw is not None else None
    reuse_raw = read_selected(candidate, "build/network/public-pass-reuse.json", MAX_TEXT)
    reuse = json.loads(reuse_raw) if reuse_raw is not None else None
    inputs, seal = network.read_inputs()
    record["launcher_inputs"] = inputs
    record["launcher_input_sha256"] = seal
    record["source"] = network.verify_source(candidate)
    origin, origin_seal = public_resume.read_origin(network)
    record["public_origin_sha256"] = origin_seal
    validate_origins(inputs, seal, record["source"], imported, reuse, origin)
    record["quiescence"] = prior_unit_state(candidate)
    total = 0
    source_total = len(imported_raw or b"") + len(reuse_raw or b"")
    for owner, name, destination, kind, limit in selected_files():
        entry = {"source": (("build/network/" if owner == "root" else "centeral/.tmp/quality-20261006/hosted-network/" + owner + "/matrix/") + name),
                 "export": destination, "kind": kind}
        try:
            if source_total >= MAX_SOURCE_TOTAL:
                raise RuntimeError("aggregate evidence source byte bound exceeded")
            raw = read_selected(candidate, entry["source"], min(limit, MAX_SOURCE_TOTAL - source_total))
            if raw is None:
                record["missing"].append(destination)
                continue
            entry.update(source_sha256=digest(raw), source_bytes=len(raw))
            source_total += len(raw)
            if kind == "verified-binary":
                if imported is None:
                    raise RuntimeError("authenticated runtime identity missing for binary export")
                if name in ("worker", "imported/" + network.WORKER):
                    expected = imported["worker"]["sha256"]
                    if len(raw) != imported["worker"]["bytes"]:
                        raise RuntimeError("worker size differs")
                elif name == "runtime-artifact.zip":
                    expected = imported["archive_sha256"]
                else:
                    if reuse is None:
                        raise RuntimeError("authenticated prior-public origin missing")
                    expected = reuse["origin"]["archive_sha256"]
                    if len(raw) != reuse["origin"]["archive_bytes"]:
                        raise RuntimeError("prior public archive size differs")
                if digest(raw) != expected:
                    raise RuntimeError("authenticated binary/archive identity differs")
            if kind == "timing-original":
                validate_timing(raw)
            if kind.endswith("-projection"):
                function = {"worker-projection": projection.project_private_worker,
                            "guard-projection": projection.project_matrix_guard,
                            "results-projection": projection.project_matrix_results}[kind]
                exported, details = function(raw)
                if (details.get("source_sha256") != digest(raw) or details.get("source_bytes") != len(raw)
                        or details.get("projected_sha256") != digest(exported) or details.get("projected_bytes") != len(exported)):
                    raise RuntimeError("projection byte identity differs from selected evidence")
                entry["projection"] = details
                if kind == "guard-projection":
                    command_raw = read_selected(candidate, "build/network/" + name[:-4] + ".json", min(MAX_TEXT, MAX_SOURCE_TOTAL - source_total))
                    source_total += len(command_raw or b"")
                    if command_raw is None or json.loads(command_raw).get("log_sha256") != digest(raw):
                        raise RuntimeError("guard log differs from original command receipt")
            else:
                exported = raw
            if len(record["files"]) >= MAX_FILES or total + len(exported) > MAX_TOTAL:
                raise RuntimeError("aggregate evidence export bound exceeded")
            write_owned(output, destination, exported, uid, gid)
            total += len(exported)
            entry.update(export_sha256=digest(exported), export_bytes=len(exported))
            record["files"].append(entry)
        except Exception as error:
            entry["error_type"] = type(error).__name__
            entry["error"] = str(error) if type(error) is RuntimeError else "selected evidence could not be collected"
            record["errors"].append(entry)
    record["exported_bytes"] = total
    record["selected_source_bytes"] = source_total
    record["status"] = "success" if not record["errors"] else "incomplete"
    record["qualification_success_claim"] = False
    write_record(output, "export-manifest.json", record, uid, gid)
    return record

def validate_origins(inputs, seal, source, imported, reuse, origin):
    pinned = origin["runtime_import"]
    if (inputs != pinned["launcher_inputs"] or seal != pinned["launcher_input_sha256"]
            or source != origin["source"]):
        raise RuntimeError("collector source or launcher differs from pinned runtime origin")
    if imported is not None and imported != pinned:
        raise RuntimeError("runtime import receipt differs from pinned authenticated origin")
    if reuse is not None and (reuse.get("status") != "success" or reuse.get("origin") != origin
                              or reuse.get("tests_executed") != 0):
        raise RuntimeError("public reuse receipt differs from pinned authenticated origin")

def paths():
    workspace = Path(os.environ["GITHUB_WORKSPACE"]).resolve()
    return workspace / "candidate", workspace / "candidate/build/network-export"

def inner(unit, uid, gid, device, inode):
    candidate, output = paths()
    info = output.lstat()
    if (os.getuid() != 0 or (info.st_dev, info.st_ino, info.st_uid, info.st_gid, stat.S_IMODE(info.st_mode))
            != (device, inode, uid, gid, 0o700) or not stat.S_ISDIR(info.st_mode)):
        raise RuntimeError("owned fresh export directory admission failed")
    memberships = [line.split(":", 2)[2] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::")]
    if len(memberships) != 1 or Path(memberships[0]).name != unit:
        raise RuntimeError("owned export cgroup membership required")
    cg = Path("/sys/fs/cgroup") / memberships[0].lstrip("/")
    record = {"schema": "centeral-network-export-cgroup-v1", "status": "failed", "unit": unit, "started_unix": time.time()}
    code = 125
    try:
        status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines() if ":" in line)
        record["no_new_privileges"] = status.get("NoNewPrivs", "").strip()
        if record["no_new_privileges"] != "1":
            raise RuntimeError("NoNewPrivileges readback required")
        record["limits"] = group.read_limits(cg)
        record["before"] = group.counters(cg)
        manifest = collect(candidate, output, uid, gid)
        record["manifest_sha256"] = network.sha(output / "export-manifest.json")
        code = 0 if manifest["status"] == "success" else 125
    except Exception as error:
        record["error_type"] = type(error).__name__
        record["error"] = str(error) if type(error) is RuntimeError else "collection stopped; selected evidence remains partial"
    finally:
        try:
            record["after"] = group.counters(cg)
            record["limits_after"] = group.read_limits(cg)
            record["resource_failures"] = group.bad_events(record["before"], record["after"]) if "before" in record else {"admission": 1}
            if record["resource_failures"] or record["limits_after"] != record.get("limits"):
                code = 125
        except Exception as error:
            record["readback_error_type"] = type(error).__name__
            code = 125
        record.update(status="success" if code == 0 else "failed", exit_code=code, finished_unix=time.time())
        write_record(output, "export-cgroup-result.json", record, uid, gid)
    return code

def outer():
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_OS") != "Linux":
        raise RuntimeError("dedicated hosted Linux export only")
    candidate, output = paths()
    uid, gid = os.getuid(), os.getgid()
    candidate_info = candidate.lstat()
    if (uid <= 0 or gid <= 0 or candidate_info.st_uid != uid or not stat.S_ISDIR(candidate_info.st_mode)
            or Path(__file__).stat().st_uid != uid):
        raise RuntimeError("actual non-root runner must own both checkouts")
    output.parent.mkdir(exist_ok=True)
    parent_info = output.parent.lstat()
    if not stat.S_ISDIR(parent_info.st_mode) or parent_info.st_uid != uid:
        raise RuntimeError("runner-owned build directory required")
    output.mkdir(mode=0o700)
    info = output.stat()
    unit = "centeral-network-export-" + uuid.uuid4().hex + ".service"
    properties = {"MemoryMax": str(network.MEMORY), "MemorySwapMax": "0", "CPUQuota": "200%",
                  "CPUQuotaPeriodSec": "100ms", "TasksMax": "512", "MemoryAccounting": "yes",
                  "CPUAccounting": "yes", "TasksAccounting": "yes", "KillMode": "control-group",
                  "RuntimeMaxSec": "180s", "TimeoutStopSec": "15s", "NoNewPrivileges": "yes"}
    environment = {key: os.environ[key] for key in ("PATH", "GITHUB_WORKSPACE", "GITHUB_ACTIONS", "RUNNER_OS",
                    "GITHUB_REPOSITORY", "GITHUB_SHA", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT") if key in os.environ}
    environment["PYTHONDONTWRITEBYTECODE"] = "1"
    argv = ["sudo", "-n", "systemd-run", "--unit=" + unit, "--wait", "--pipe", "--service-type=exec",
            "--uid=0", "--gid=0", "--working-directory=" + str(candidate)]
    argv += ["--property=" + key + "=" + value for key, value in properties.items()]
    argv += ["--setenv=" + key + "=" + value for key, value in environment.items()]
    argv += [sys.executable, str(Path(__file__).resolve()), "--inner", unit, str(uid), str(gid), str(info.st_dev), str(info.st_ino)]
    record = {"schema": "centeral-hosted-network-export-v1", "status": "failed", "unit": unit,
              "runner": {"uid": uid, "gid": gid}, "properties_requested": properties, "started_unix": time.time()}
    write_record(output, "export-start.json", record, uid, gid)
    try:
        result = subprocess.run(argv, timeout=210)
        record["systemd_run_exit_code"] = result.returncode
    except Exception as error:
        record["error_type"] = type(error).__name__
        try:
            record["cleanup_exit_code"] = subprocess.run(["sudo", "-n", "systemctl", "stop", unit], timeout=30).returncode
        except Exception as cleanup:
            record["cleanup_error_type"] = type(cleanup).__name__
    try:
        result = json.loads(read_selected(output, "export-cgroup-result.json", MAX_TEXT))
        record["inner"] = result
        passed = (record.get("systemd_run_exit_code") == 0 and result.get("status") == "success"
                  and result.get("exit_code") == 0 and result.get("unit") == unit
                  and result.get("no_new_privileges") == "1"
                  and network.limits_ok(result.get("limits")) and result.get("limits_after") == result.get("limits")
                  and result.get("resource_failures") == {})
        record["status"] = "success" if passed else "failed"
    except Exception:
        record["inner_receipt_error"] = "missing or malformed bounded collection result"
    record["finished_unix"] = time.time()
    write_record(output, "export-receipt.json", record, uid, gid)
    return 0 if record["status"] == "success" else 125

if __name__ == "__main__":
    if len(sys.argv) == 7 and sys.argv[1] == "--inner":
        raise SystemExit(inner(sys.argv[2], *map(int, sys.argv[3:])))
    if len(sys.argv) != 1:
        raise SystemExit("usage: network_export.py [--inner owned-unit uid gid device inode]")
    raise SystemExit(outer())

