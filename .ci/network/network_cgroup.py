#!/usr/bin/env python3
"""Hosted root launcher; refuse absent or malformed aggregate kernel limits."""
import copy
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import uuid
from network_qualify import MEMORY, limits_ok, root_paths, write

def read_limits(group):
    limits = {}
    for name in ("memory.max", "memory.swap.max", "pids.max"):
        value = (group / name).read_text().strip()
        if not re.fullmatch(r"[0-9]+", value):
            raise RuntimeError("finite kernel limit required: " + name)
        limits[name] = int(value)
    cpu = (group / "cpu.max").read_text().split()
    if len(cpu) != 2 or any(not re.fullmatch(r"[0-9]+", value) for value in cpu):
        raise RuntimeError("finite CPU quota required")
    limits["cpu.max"] = list(map(int, cpu))
    if not limits_ok(limits):
        raise RuntimeError("expected 6 GiB/no-swap/two-CPU/512-task limits")
    return limits

def counters(group):
    result = {}
    for name in ("memory.events", "pids.events", "cpu.stat"):
        result[name] = {key: int(value) for key, value in
                        (line.split() for line in (group / name).read_text().splitlines())}
    result["memory.peak"] = int((group / "memory.peak").read_text())
    return result

def bad_events(before, after):
    fields = {"memory.events": ("oom", "oom_kill", "oom_group_kill"), "pids.events": ("max",)}
    return {section + "." + key: after[section].get(key, 0) - before[section].get(key, 0)
            for section, names in fields.items() for key in names
            if after[section].get(key, 0) > before[section].get(key, 0)}

def normalize_addresses(value):
    result = copy.deepcopy(value)
    if not isinstance(result, list):
        raise RuntimeError("malformed host address observation")
    for interface in result:
        for address in interface.get("addr_info", []):
            for field in ("valid_life_time", "preferred_life_time"):
                address.pop(field, None)
    return result

def host_network_state():
    def configuration(value):
        if isinstance(value, list):
            return [configuration(child) for child in value]
        if isinstance(value, dict):
            return {key: ({name: child for name, child in item.items() if name not in {"packets", "bytes"}}
                          if key == "counter" and isinstance(item, dict) else configuration(item))
                    for key, item in value.items()}
        return value
    return {"netns": os.readlink("/proc/self/ns/net"), "mountns": os.readlink("/proc/self/ns/mnt"),
            "mountinfo": Path("/proc/self/mountinfo").read_text(),
            "links": subprocess.check_output(["ip", "-j", "link", "show"], text=True, timeout=10),
            "addresses": normalize_addresses(json.loads(subprocess.check_output(["ip", "-j", "addr", "show"], text=True, timeout=10))),
            "routes": subprocess.check_output(["ip", "-j", "route", "show", "table", "all"], text=True, timeout=10),
            "firewall_configuration": configuration(json.loads(subprocess.check_output(["nft", "-j", "list", "ruleset"], text=True, timeout=10)))}

def inner(unit):
    candidate, output = root_paths()
    record = {"status": "failed", "unit": unit, "started_unix": time.time()}
    code = 125
    try:
        memberships = [line.split(":", 2)[2] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::")]
        if len(memberships) != 1 or Path(memberships[0]).name != unit or os.getuid() != 0:
            raise RuntimeError("owned root systemd cgroup membership required")
        group = Path("/sys/fs/cgroup") / memberships[0].lstrip("/")
        record["limits"] = read_limits(group)
        record["before"] = counters(group)
        host_before = host_network_state()
        write(output / "host-network-before.json", host_before)
        write(output / "network-cgroup-start.json", record)
        result = subprocess.run([sys.executable, str(Path(__file__).with_name("network_qualify.py")), "qualify"], cwd=candidate)
        code = result.returncode
        record["command_exit_code"] = code
        record["after"] = counters(group)
        record["limits_after"] = read_limits(group)
        record["resource_failures"] = bad_events(record["before"], record["after"])
        host_after = host_network_state()
        write(output / "host-network-after.json", host_after)
        record["host_network_unchanged"] = host_before == host_after
        if record["resource_failures"] or not record["host_network_unchanged"]:
            code = 125
        record["status"] = "success" if code == 0 else ("contaminated" if code == 75 else "failed")
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
        code = 125
    record["finished_unix"] = time.time()
    record["exit_code"] = code
    write(output / "network-cgroup-result.json", record)
    return code

def outer():
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_OS") != "Linux":
        raise RuntimeError("dedicated hosted Linux only; no watchdog fallback")
    candidate, output = root_paths()
    launcher = Path(__file__).resolve()
    runner = {"uid": os.getuid(), "gid": os.getgid()}
    if runner["uid"] <= 0 or runner["gid"] <= 0 or candidate.stat().st_uid != runner["uid"] or launcher.stat().st_uid != runner["uid"]:
        raise RuntimeError("actual non-root hosted checkout owner required before entering root unit")
    unit = "centeral-network-" + uuid.uuid4().hex + ".service"
    properties = {"MemoryMax": str(MEMORY), "MemorySwapMax": "0", "CPUQuota": "200%",
                  "CPUQuotaPeriodSec": "100ms", "TasksMax": "512", "MemoryAccounting": "yes",
                  "CPUAccounting": "yes", "TasksAccounting": "yes", "KillMode": "control-group",
                  "RuntimeMaxSec": "6900s", "TimeoutStopSec": "15s", "NoNewPrivileges": "yes"}
    environment = {key: os.environ[key] for key in ("PATH", "GITHUB_WORKSPACE", "GITHUB_ACTIONS", "RUNNER_OS",
                   "GITHUB_REPOSITORY", "GITHUB_SHA", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT") if key in os.environ}
    environment.update({"PYTHONDONTWRITEBYTECODE": "1", "RUST_TEST_THREADS": "1"})
    environment.update({"CENTERAL_NETWORK_RUNNER_UID": str(runner["uid"]), "CENTERAL_NETWORK_RUNNER_GID": str(runner["gid"])})
    tmp = output / "tmp"
    tmp.mkdir()
    environment["TMPDIR"] = str(tmp)
    command = ["sudo", "-n", "systemd-run", "--unit=" + unit, "--wait", "--pipe", "--service-type=exec",
               "--uid=0", "--gid=0", "--working-directory=" + str(candidate)]
    command += ["--property=" + key + "=" + value for key, value in properties.items()]
    command += ["--setenv=" + key + "=" + value for key, value in environment.items()]
    command += [sys.executable, str(launcher), "--inner", unit]
    record = {"status": "failed", "unit": unit, "properties_requested": properties, "started_unix": time.time()}
    record["runner_identity"] = runner
    write(output / "hosted-network-cgroup-start.json", record)
    try:
        result = subprocess.run(command, timeout=7020)
        record["systemd_run_exit_code"] = result.returncode
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
        record["systemd_run_exit_code"] = None
        # Only the random systemd unit created by this invocation is owned.
        try:
            record["cleanup_exit_code"] = subprocess.run(["sudo", "-n", "systemctl", "stop", unit], timeout=30).returncode
        except Exception as cleanup:
            record["cleanup_error"] = str(cleanup)
    return finalize_outer(record, output / "network-cgroup-result.json", output / "hosted-network-cgroup-receipt.json")

def finalize_outer(record, result_path, receipt_path):
    record["status"] = "failed"
    record.pop("inner", None)
    try:
        inner = json.loads(Path(result_path).read_text())
        if not isinstance(inner, dict):
            raise RuntimeError("inner result must be a JSON object")
        record["inner"] = inner
    except Exception as error:
        record["inner_receipt_error"] = type(error).__name__ + ": " + str(error)
    inner = record.get("inner", {})
    verified = (inner.get("unit") == record["unit"] and limits_ok(inner.get("limits", {}))
                and inner.get("limits_after") == inner.get("limits")
                and inner.get("resource_failures") == {} and inner.get("host_network_unchanged") is True)
    passed = (verified and record.get("systemd_run_exit_code") == 0 and inner.get("status") == "success"
              and inner.get("command_exit_code") == 0 and inner.get("exit_code") == 0)
    contaminated = (verified and inner.get("status") == "contaminated" and inner.get("command_exit_code") == 75
                    and inner.get("exit_code") == 75 and record.get("systemd_run_exit_code") == 75)
    record["status"] = "success" if passed else ("contaminated" if contaminated else "failed")
    record["finished_unix"] = time.time()
    write(receipt_path, record)
    return 0 if passed else (75 if contaminated else 125)

if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--inner":
        raise SystemExit(inner(sys.argv[2]))
    if len(sys.argv) != 1:
        raise SystemExit("usage: network_cgroup.py [--inner owned-unit]")
    raise SystemExit(outer())
