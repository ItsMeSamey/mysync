#!/usr/bin/env python3
"""Bounded, opt-in ADB transport for tests/live_android_pairing.rs.

Run from the Centeral repository. Never clears, uninstalls, logs out, or replaces
an Android account. Source/APK receipts are qualification evidence, not signing.
"""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import time
import uuid

PACKAGE = "com.smallthingz.centeral"
ACK = "I_OWN_THIS_FRESH_TEST_INSTALL"
OWNER_FILE = "files/quality-owner.json"
RESULT_FILE = "files/debug-command-result.json"
MAX_RESULT = 64 * 1024 * 1024


def checked_path(value, temporary=False):
    path = Path(value)
    if path.is_absolute() or ".." in path.parts or not path.parts:
        raise RuntimeError("paths must be repository-relative without parent traversal")
    if temporary and path.parts[0] != ".tmp":
        raise RuntimeError("qualification artifacts must be under project .tmp")
    for part in [path, *path.parents]:
        if part.is_symlink():
            raise RuntimeError("qualification paths must not traverse symlinks")
    return path


def sha(data):
    return hashlib.sha256(data).hexdigest()


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    temporary = path.with_name(path.name + "." + uuid.uuid4().hex)
    with temporary.open("x", encoding="utf-8") as stream:
        os.chmod(temporary, 0o600)
        json.dump(value, stream, sort_keys=True)
        stream.write("\n")
    temporary.replace(path)


def source_state():
    """Hash actual tracked and untracked source, including dirty vendored crates."""
    names = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        check=True, capture_output=True, timeout=30,
    ).stdout.split(b"\0")
    paths = sorted(set(os.fsdecode(name) for name in names if name))
    digest = hashlib.sha256()
    count = 0
    for name in paths:
        path = Path(name)
        if any(part in {".tmp", ".git", ".gradle", ".cxx", "target", "build", "node_modules"} for part in path.parts):
            continue
        if not path.is_file():
            continue
        digest.update(name.encode() + b"\0" + hashlib.sha256(path.read_bytes()).digest())
        count += 1
    head = subprocess.run(["git", "rev-parse", "HEAD"], check=True, capture_output=True, timeout=15).stdout.decode().strip()
    return {"head": head, "source_sha256": digest.hexdigest(), "source_files": count}


def locations():
    return (
        checked_path(os.environ.get("CENTERAL_ANDROID_APK", "android/app/build/outputs/apk/debug/app-debug.apk")),
        checked_path(os.environ.get("CENTERAL_ANDROID_BUILD_RECEIPT", ".tmp/quality-20261006/android-build.json"), True),
        checked_path(os.environ["CENTERAL_ANDROID_EVIDENCE"], True),
    )


class Android:
    def __init__(self):
        if os.environ.get("CENTERAL_ANDROID_TEST_OWNED") != ACK:
            raise RuntimeError("explicit fresh-test-install ownership acknowledgement is required")
        self.owner = os.environ.get("CENTERAL_ANDROID_OWNER", "")
        if not re.fullmatch(r"[0-9a-f]{32}", self.owner):
            raise RuntimeError("CENTERAL_ANDROID_OWNER must be a persistent random 32-hex token")
        self.serial = os.environ.get("CENTERAL_ANDROID_SERIAL", "")
        if not re.fullmatch(r"[A-Za-z0-9_.:-]+", self.serial):
            raise RuntimeError("one explicit CENTERAL_ANDROID_SERIAL is required")
        self.adb = os.environ.get("CENTERAL_ADB", "adb")
        if Path(self.adb).is_absolute():
            raise RuntimeError("CENTERAL_ADB must be on PATH or repository-relative")
        self.apk, self.receipt, self.evidence = locations()

    def adb_command(self, args, data=None, allow_failure=False):
        result = subprocess.run(
            [self.adb, "-s", self.serial, *args],
            input=data, capture_output=True, timeout=45,
        )
        if len(result.stdout) > MAX_RESULT:
            raise RuntimeError("ADB result exceeded the qualification size bound")
        if result.returncode and not allow_failure:
            # Do not print argv: pairing extras contain a single-use capability.
            raise RuntimeError("ADB failed: " + result.stderr.decode(errors="replace")[:1000])
        return result

    def remote(self, args, data=None, mode="shell", allow_failure=False):
        return self.adb_command([mode, shlex.join(args)], data, allow_failure)

    def private(self, args, data=None, allow_failure=False):
        return self.remote(["run-as", PACKAGE, *args], data, "exec-in" if data is not None else "exec-out", allow_failure)

    def upload(self, name, data):
        if name not in {OWNER_FILE, "files/quality-request.json"}:
            raise RuntimeError("unexpected private output filename")
        self.private(["sh", "-c", "mkdir -p files && umask 077 && cat > " + shlex.quote(name)], data)

    def build_guard(self):
        receipt = json.loads(self.receipt.read_text())
        current = source_state()
        if receipt.get("build_exit_code") != 0 or any(receipt.get(k) != current[k] for k in current):
            raise RuntimeError("missing/stale successful build receipt for current source")
        expected = sha(self.apk.read_bytes())
        if expected != receipt["apk_sha256"]:
            raise RuntimeError("APK changed after the recorded build")
        paths = self.remote(["pm", "path", PACKAGE]).stdout.decode().splitlines()
        if len(paths) != 1 or not paths[0].startswith("package:"):
            raise RuntimeError("expected exactly one installed base APK")
        installed = self.remote(["cat", paths[0].removeprefix("package:")], mode="exec-out").stdout
        if sha(installed) != expected:
            raise RuntimeError("installed APK differs from the source-qualified APK")
        return receipt

    def begin(self, command, extras=None):
        if command not in {"bootstrap", "join-device", "request"}:
            raise RuntimeError("command is outside the non-resetting qualification allowlist")
        request_id = uuid.uuid4().hex
        args = ["am", "start", "-W", "-n", PACKAGE + "/.DebugCommandActivity",
                "--es", "command", command, "--es", "request_id", request_id]
        for key, value in (extras or {}).items():
            args += ["--es", key, str(value)]
        started = self.remote(args)
        output = started.stdout.decode(errors="replace")
        if "Error:" in output or "Exception" in output:
            raise RuntimeError("Android activity rejected the debug request")
        write_json(self.evidence / (request_id + ".pending.json"),
                   {"request_id": request_id, "command": command, "started": time.time()})
        return request_id

    def finish(self, request_id, timeout=120):
        if not re.fullmatch(r"[0-9a-f]{32}", request_id):
            raise RuntimeError("invalid request correlation ID")
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            result = self.private(["cat", RESULT_FILE], allow_failure=True)
            if result.returncode == 0:
                try:
                    outer = json.loads(result.stdout)
                except (ValueError, UnicodeError):
                    outer = {}
                if outer.get("request_id") == request_id:
                    if outer.get("ok") is not True or not isinstance(outer.get("value"), str):
                        raise RuntimeError("Android debug command failed: " + str(outer.get("error", "malformed result"))[:1000])
                    value = json.loads(outer["value"])
                    write_json(self.evidence / (request_id + ".completed.json"),
                               {"request_id": request_id, "completed": time.time(),
                                "response_bytes": len(result.stdout), "response_sha256": sha(result.stdout)})
                    return value
            time.sleep(0.25)
        raise RuntimeError("Android command completion deadline expired; do not start another command")

    def prepare(self, public_id):
        if not re.fullmatch(r"[0-9a-f]{64}", public_id):
            raise RuntimeError("invalid synthetic host account identity")
        if self.evidence.exists():
            raise RuntimeError("choose a new empty CENTERAL_ANDROID_EVIDENCE for each run")
        receipt = self.build_guard()
        self.evidence.mkdir(parents=True, mode=0o700)
        wanted = {"owner": self.owner, "account_public_id": public_id, "purpose": "centeral-physical-quality"}
        result = self.private(["sh", "-c",
            "if test -L files || test -L " + OWNER_FILE + "; then exit 73; fi; "
            "if test -e " + OWNER_FILE + "; then cat " + OWNER_FILE + "; else printf MISSING; fi"])
        if result.stdout == b"MISSING":
            files = self.private(["sh", "-c", "if test -d files; then ls -A files; fi"]).stdout.strip()
            if files:
                raise RuntimeError("unowned app-private files exist; refusing to adopt or reset this installation")
            self.upload(OWNER_FILE, json.dumps(wanted).encode())
        elif json.loads(result.stdout) != wanted:
            raise RuntimeError("Android installation belongs to another/unknown test fixture")
        identity = self.finish(self.begin("bootstrap"))
        fresh = identity.get("authenticated") is False
        if not fresh and identity.get("public_id") != public_id:
            raise RuntimeError("Android account does not match the owned synthetic fixture; refusing replacement")
        record = {"serial": self.serial, "fresh": fresh, "build": receipt,
                  "android_release": self.remote(["getprop", "ro.build.version.release"]).stdout.decode().strip(),
                  "android_sdk": self.remote(["getprop", "ro.build.version.sdk"]).stdout.decode().strip(),
                  "abi": self.remote(["getprop", "ro.product.cpu.abi"]).stdout.decode().strip()}
        write_json(self.evidence / "preflight.json", record)
        return record


def main():
    operation = sys.argv[1]
    if operation == "fingerprint":
        print(json.dumps(source_state()))
        return
    if operation == "record-build":
        if len(sys.argv) < 4 or sys.argv[2] != "--":
            raise RuntimeError("record-build requires -- followed by the actual build command")
        apk, receipt, _ = locations()
        before = source_state()
        # Inherit output for the build owner; write a receipt only after real success.
        completed = subprocess.run(sys.argv[3:], check=True)
        after = source_state()
        if before != after:
            raise RuntimeError("source changed during Android build; no receipt recorded")
        record = {**after, "apk_sha256": sha(apk.read_bytes()), "build_exit_code": completed.returncode,
                  "built_at_unix": time.time()}
        write_json(receipt, record)
        print(json.dumps(record))
        return
    android = Android()
    if operation == "prepare":
        value = android.prepare(sys.argv[2])
    elif operation == "begin":
        spec = json.loads(checked_path(sys.argv[2], True).read_text())
        extras = spec.get("extras", {})
        if "invite" in spec:
            extras["invite_base64"] = base64.b64encode(spec["invite"].encode()).decode()
        value = {"request_id": android.begin(spec["command"], extras)}
    elif operation == "finish":
        value = android.finish(sys.argv[2])
    elif operation == "request":
        request = checked_path(sys.argv[2], True).read_bytes()
        if not 0 < len(request) <= 32 * 1024 * 1024:
            raise RuntimeError("request file size is outside the debug transport bound")
        json.loads(request)
        android.upload("files/quality-request.json", request)
        value = android.finish(android.begin("request", {
            "app_id": "com.centeral.live-android-test", "request_file": "quality-request.json",
        }))
    elif operation == "verify":
        current = android.build_guard()
        before = json.loads((android.evidence / "preflight.json").read_text())["build"]
        if current != before:
            raise RuntimeError("build evidence changed during runtime qualification")
        write_json(android.evidence / "source-guard.json", {"passed": True, **current})
        value = {"passed": True}
    else:
        raise RuntimeError("unknown helper operation")
    print(json.dumps(value, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print("Android proof: " + str(error), file=sys.stderr)
        sys.exit(1)

