#!/usr/bin/env python3
"""Hard hosted cgroup limits. This must never fall back to a sampling watchdog."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
import uuid
from runtime_common import RUST_PROFILE_OVERRIDES, write_json
MEMORY = 6 * 1024 ** 3
TASKS = 512

def read_limits(cgroup):
    def scalar(name):
        value = (cgroup / name).read_text().strip()
        if not re.fullmatch(r"[0-9]+", value):
            raise RuntimeError("missing/malformed finite " + name)
        return int(value)
    cpu = (cgroup / "cpu.max").read_text().split()
    if len(cpu) != 2 or not all(re.fullmatch(r"[0-9]+", value) for value in cpu):
        raise RuntimeError("missing/malformed finite cpu.max")
    result = {"memory.max": scalar("memory.max"), "memory.swap.max": scalar("memory.swap.max"),
              "pids.max": scalar("pids.max"), "cpu.max": list(map(int, cpu))}
    if result["memory.max"] != MEMORY or result["memory.swap.max"] != 0 or result["pids.max"] != TASKS:
        raise RuntimeError("required memory/swap/task hard limits were not applied")
    if result["cpu.max"][1] <= 0 or result["cpu.max"][0] != 2 * result["cpu.max"][1]:
        raise RuntimeError("required aggregate two-CPU quota was not applied")
    return result

def counters(cgroup):
    result = {}
    for name in ("memory.events", "pids.events", "cpu.stat"):
        values = {}
        for line in (cgroup / name).read_text().splitlines():
            key, value = line.split()
            values[key] = int(value)
        result[name] = values
    result["memory.peak"] = int((cgroup / "memory.peak").read_text())
    return result

def bad_events(before, after):
    keys = {"memory.events": ("oom", "oom_kill", "oom_group_kill"), "pids.events": ("max",)}
    return {section + "." + key: after[section].get(key, 0) - before[section].get(key, 0)
            for section, names in keys.items() for key in names
            if after[section].get(key, 0) > before[section].get(key, 0)}

def inner(unit, platform):
    root = Path(os.environ["QUALIFICATION_ROOT"])
    evidence = root / "build/evidence" / platform
    evidence.mkdir(parents=True, exist_ok=True)
    record = {"status": "failed", "unit": unit, "platform": platform, "started_unix": time.time()}
    code = 125
    try:
        membership = [line.split(":", 2)[2] for line in Path("/proc/self/cgroup").read_text().splitlines()
                      if line.startswith("0::")]
        if len(membership) != 1 or Path(membership[0]).name != unit:
            raise RuntimeError("process did not enter its owned private systemd cgroup")
        cgroup = Path("/sys/fs/cgroup") / membership[0].lstrip("/")
        record["cgroup"] = str(cgroup)
        record["limits"] = read_limits(cgroup)
        record["before"] = counters(cgroup)
        write_json(evidence / "cgroup-start.json", record)
        result = subprocess.run([sys.executable, ".ci/runtime/runtime_qualify.py", platform], cwd=root)
        code = result.returncode
        record["command_exit_code"] = code
        record["after"] = counters(cgroup)
        record["limits_after"] = read_limits(cgroup)
        record["resource_failures"] = bad_events(record["before"], record["after"])
        if record["resource_failures"]:
            code = 125
        if code == 0:
            record["status"] = "success"
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
        code = 125
    record["finished_unix"] = time.time()
    record["exit_code"] = code
    write_json(evidence / "cgroup-result.json", record)
    return code if 0 <= code <= 255 else 125

def outer(platform):
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_OS") != "Linux":
        raise RuntimeError("this hard-limit launcher is for ephemeral hosted Linux qualification only")
    root = Path(os.environ["GITHUB_WORKSPACE"]).resolve()
    if Path.cwd().resolve() != root:
        raise RuntimeError("run from the checked-out snapshot root")
    evidence = root / "build/evidence" / platform
    evidence.mkdir(parents=True, exist_ok=True)
    unit = "centeral-quality-" + platform + "-" + uuid.uuid4().hex + ".service"
    exported = {key: os.environ[key] for key in ("PATH", "JAVA_HOME", "ANDROID_HOME", "ANDROID_SDK_ROOT",
                "RUSTUP_HOME", "GITHUB_REPOSITORY", "GITHUB_SHA", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT",
                "GITHUB_SERVER_URL", "QUALIFICATION_ANDROID_KEYSTORE",
                "QUALIFICATION_ANDROID_CERT_SHA256") if key in os.environ}
    exported.update({"QUALIFICATION_ROOT": str(root), "QUALIFICATION_EVIDENCE": str(evidence),
                     "PYTHONDONTWRITEBYTECODE": "1", "CARGO_BUILD_JOBS": "2", "CARGO_TERM_COLOR": "never",
                     "RAYON_NUM_THREADS": "2", "CMAKE_BUILD_PARALLEL_LEVEL": "2",
                     "RUST_TEST_THREADS": "1", "CARGO_INCREMENTAL": "0"})
    # Debug information only: retain optimization, assertions and release/custom profiles.
    exported.update(RUST_PROFILE_OVERRIDES)
    folders = {"CARGO_HOME": "build/cargo-home", "CARGO_TARGET_DIR": "build/target",
               "GRADLE_USER_HOME": "build/gradle-home", "TMPDIR": "build/tmp", "ANDROID_USER_HOME": "build/android-user-home",
               "XDG_CACHE_HOME": "build/xdg-cache", "XDG_CONFIG_HOME": "build/xdg-config",
               "XDG_DATA_HOME": "build/xdg-data"}
    for key, relative in folders.items():
        path = root / relative
        path.mkdir(parents=True, exist_ok=True)
        exported[key] = str(path)
    # Retain the installed Rust shim path after using a project-private CARGO_HOME.
    exported["PATH"] = os.environ["PATH"]
    argv = ["sudo", "-n", "systemd-run", "--unit=" + unit, "--wait", "--pipe", "--service-type=exec",
            "--uid=" + str(os.getuid()), "--gid=" + str(os.getgid()), "--working-directory=" + str(root)]
    properties = {"MemoryMax": str(MEMORY), "MemorySwapMax": "0", "CPUQuota": "200%",
                  "CPUQuotaPeriodSec": "100ms", "TasksMax": str(TASKS), "MemoryAccounting": "yes",
                  "CPUAccounting": "yes", "TasksAccounting": "yes", "KillMode": "control-group",
                  "TimeoutStopSec": "15s", "RuntimeMaxSec": "6900s", "NoNewPrivileges": "yes"}
    argv += ["--property=" + key + "=" + value for key, value in properties.items()]
    argv += ["--setenv=" + key + "=" + value for key, value in exported.items()]
    argv += [sys.executable, str(root / ".ci/runtime/cgroup_run.py"), "--inner", unit, platform]
    record = {"unit": unit, "properties_requested": properties, "status": "failed", "started_unix": time.time()}
    try:
        completed = subprocess.run(argv, timeout=7020)
        record["systemd_run_exit_code"] = completed.returncode
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
        record["systemd_run_exit_code"] = None
        # Signal only this random, directly-created hosted qualification unit.
        try:
            stopped = subprocess.run(["sudo", "-n", "systemctl", "stop", unit], timeout=30, check=False)
            record["cleanup_exit_code"] = stopped.returncode
        except Exception as cleanup_error:
            record["cleanup_error"] = type(cleanup_error).__name__ + ": " + str(cleanup_error)
    finally:
        try:
            shown = subprocess.run(["sudo", "-n", "systemctl", "show", unit,
                "--property=Result,ExecMainCode,ExecMainStatus,ControlGroup,MemoryPeak,CPUUsageNSec"],
                capture_output=True, text=True, timeout=30)
            record["systemd_show_exit_code"] = shown.returncode
            record["systemd_show"] = shown.stdout
            record["systemd_show_stderr"] = shown.stderr
        except Exception as show_error:
            record["systemd_show_exit_code"] = None
            record["systemd_show_error"] = type(show_error).__name__ + ": " + str(show_error)
        result_path = evidence / "cgroup-result.json"
        if result_path.is_file():
            try:
                record["inner"] = json.loads(result_path.read_text())
            except Exception as receipt_error:
                record["inner_receipt_error"] = type(receipt_error).__name__ + ": " + str(receipt_error)
        # Successful transient units may already have been garbage-collected.
        # The inner receipt contains the kernel limits and final counters.
        passed = (record["systemd_run_exit_code"] == 0
                  and record.get("inner", {}).get("status") == "success"
                  and record.get("inner", {}).get("unit") == unit)
        record["status"] = "success" if passed else "failed"
        record["finished_unix"] = time.time()
        write_json(evidence / "hosted-cgroup-receipt.json", record)
    return 0 if passed else 125

if __name__ == "__main__":
    if sys.argv[1] == "--inner":
        sys.exit(inner(sys.argv[2], sys.argv[3]))
    if len(sys.argv) != 2 or sys.argv[1] not in {"linux", "android"}:
        raise SystemExit("usage: cgroup_run.py linux|android")
    sys.exit(outer(sys.argv[1]))

