"""Logged hosted build commands. No project work starts on import."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import time

RUST_PROFILE_OVERRIDES = {"CARGO_PROFILE_DEV_DEBUG": "0", "CARGO_PROFILE_TEST_DEBUG": "0"}

class CommandExitError(RuntimeError):
    """A normally reaped nonzero exit with complete command evidence."""
    def __init__(self, message, record):
        super().__init__(message)
        self.record = dict(record)

def filesystem_space(root):
    usage = shutil.disk_usage(root)
    return {"path": ".", "total_bytes": usage.total,
            "used_bytes": usage.used, "free_bytes": usage.free}

def sha_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for data in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(data)
    return digest.hexdigest()

def write_json(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".pending")
    temporary.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    temporary.replace(path)

def run_command(name, argv, cwd=None, timeout=2400, env=None, input_data=None):
    if not re.fullmatch(r"[a-zA-Z0-9_.-]+", name):
        raise ValueError("invalid evidence command name")
    root = Path(os.environ["QUALIFICATION_ROOT"])
    evidence = Path(os.environ["QUALIFICATION_EVIDENCE"])
    evidence.mkdir(parents=True, exist_ok=True)
    log = evidence / (name + ".log")
    if log.exists():
        raise RuntimeError("command evidence already exists: " + name)
    started = time.time()
    record = {"name": name, "argv": list(map(str, argv)),
              "cwd": str(Path(cwd or root).relative_to(root)),
              "started_unix": started, "log": str(log.relative_to(root))}
    print("START " + name, flush=True)
    child = None
    timed_out = False
    try:
        record["filesystem_before"] = filesystem_space(root)
        with log.open("xb") as stream:
            child = subprocess.Popen(list(map(str, argv)), cwd=cwd or root, env=env,
                                     stdin=subprocess.PIPE if input_data is not None else subprocess.DEVNULL,
                                     stdout=stream, stderr=subprocess.STDOUT)
            record["child_pid"] = child.pid
            try:
                child.communicate(input=input_data, timeout=timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                raise
    except BaseException as error:
        record["error"] = type(error).__name__ + ": " + str(error)
        if child is not None and child.poll() is None:
            try:
                # The retained, unreaped Popen child is ours; no process-group
                # signals or PID scans. Its descendants stay in the owned unit.
                child.kill()
                child.wait(timeout=15)
            except Exception as cleanup_error:
                record["child_cleanup_error"] = type(cleanup_error).__name__ + ": " + str(cleanup_error)
    record["exit_code"] = child.returncode if child is not None else None
    record["timed_out"] = timed_out
    record["finished_unix"] = time.time()
    # Preserve the real exit/signal before log hashing or any post-check can fail.
    write_json(evidence / (name + ".child-exit.json"), dict(record))
    try:
        record["filesystem_after"] = filesystem_space(root)
    except Exception as space_error:
        record["filesystem_after_error"] = type(space_error).__name__ + ": " + str(space_error)
    try:
        record["log_sha256"] = sha_file(log)
    except Exception as hash_error:
        record["log_hash_error"] = type(hash_error).__name__ + ": " + str(hash_error)
    write_json(evidence / (name + ".json"), record)
    print("END " + name + " exit=" + str(record["exit_code"]), flush=True)
    if (record["exit_code"] != 0 or timed_out or "error" in record
            or "log_hash_error" in record or "filesystem_after_error" in record):
        if log.is_file():
            with log.open("rb") as stream:
                stream.seek(max(0, log.stat().st_size - 16000))
                print(stream.read().decode(errors="replace"), flush=True)
        message = "command failed: " + name + " (see " + str(log) + ")"
        if (isinstance(record["exit_code"], int) and record["exit_code"] > 0
                and not timed_out and not any(key in record for key in
                    ("error", "child_cleanup_error", "log_hash_error", "filesystem_after_error"))):
            raise CommandExitError(message, record)
        raise RuntimeError(message)
    return record

def artifact(root, path, **metadata):
    path = Path(path)
    return {"path": str(path.relative_to(root)), "bytes": path.stat().st_size,
            "sha256": sha_file(path), **metadata}

