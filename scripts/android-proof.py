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
import stat
import subprocess
import sys
import time
import uuid

PACKAGE = "com.smallthingz.centeral"
ACK = "I_OWN_THIS_FRESH_TEST_INSTALL"
OWNER_FILE = "files/quality-owner.json"
RESULT_FILE = "files/debug-command-result.json"
MAX_RESULT = 64 * 1024 * 1024
SOURCE_PROJECTS = ("centeral", "centeralsync", "centeralssh")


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


def repository_state(root):
    """Hash one exact Git working tree, including dirty and untracked source."""
    if root.is_symlink() or not root.is_dir():
        raise RuntimeError("missing or symlinked source repository: " + root.name)
    top = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"], cwd=root,
        check=True, capture_output=True, timeout=15,
    ).stdout.decode().strip()
    if Path(top).resolve() != root.resolve():
        raise RuntimeError("source directory is not its own Git working tree: " + root.name)
    names = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=root, check=True, capture_output=True, timeout=30,
    ).stdout.split(b"\0")
    paths = sorted(set(os.fsdecode(name) for name in names if name))
    digest = hashlib.sha256()
    count = 0
    for name in paths:
        relative = Path(name)
        if any(part in {".tmp", ".git", ".gradle", ".cxx", "target", "build", "node_modules"} for part in relative.parts):
            continue
        path = root / relative
        if any((root / part).is_symlink() for part in (relative, *relative.parents)):
            raise RuntimeError("source traverses a symlink: " + root.name + "/" + name)
        if not path.is_file():
            continue
        digest.update(name.encode() + b"\0" + hashlib.sha256(path.read_bytes()).digest())
        count += 1
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=root,
                          check=True, capture_output=True, timeout=15).stdout.decode().strip()
    return {"head": head, "source_sha256": digest.hexdigest(), "source_files": count}


def source_state():
    """Keep the flat Main fingerprint and require all three current siblings."""
    main = Path.cwd()
    repositories = {name: repository_state(main if name == "centeral" else main.parent / name)
                    for name in SOURCE_PROJECTS}
    return {**repositories["centeral"], "source_repositories": repositories}


def locations():
    return (
        checked_path(os.environ.get("CENTERAL_ANDROID_APK", "android/app/build/outputs/apk/debug/app-debug.apk")),
        checked_path(os.environ.get("CENTERAL_ANDROID_BUILD_RECEIPT", ".tmp/quality-20261006/android-build.json"), True),
        checked_path(os.environ["CENTERAL_ANDROID_EVIDENCE"], True),
    )


def test_build_locations():
    return (
        checked_path(os.environ.get("CENTERAL_ANDROID_TEST_EXECUTABLE",
                                    ".tmp/physical-proof/artifacts/live_android_pairing"), True),
        checked_path(os.environ.get("CENTERAL_ANDROID_TEST_BUILD_RECEIPT",
                                    ".tmp/physical-proof/test-build.json"), True),
    )


def checked_test_executable(value):
    path = checked_path(value, True)
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or not info.st_size or not info.st_mode & 0o111:
        raise RuntimeError("physical test must be a nonempty regular executable under .tmp")
    return path


def test_executable_guard(receipt, current):
    if receipt.get("kind") == "imported-hosted-build":
        test_build = receipt  # Already authenticated against the hosted archive/origin.
    else:
        _, path = test_build_locations()
        test_build = json.loads(path.read_text())
        if (test_build.get("kind") != "local-physical-test-build"
                or test_build.get("build_exit_code") != 0
                or any(test_build.get(k) != current[k] for k in current)):
            raise RuntimeError("missing/stale successful physical test build receipt for current source")
        # Both runtime guards retain and compare this receipt, not just its file path.
        receipt = {**receipt, "physical_test_build": test_build}
    running = checked_test_executable(os.environ["CENTERAL_ANDROID_RUNNING_TEST_EXECUTABLE"])
    recorded = checked_test_executable(test_build["physical_test_executable"])
    if running != recorded or sha_path(running) != test_build["physical_test_sha256"]:
        raise RuntimeError("running physical test differs from the recorded executable")
    return receipt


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
        try:
            result = subprocess.run(
                [self.adb, "-s", self.serial, *args],
                input=data, capture_output=True, timeout=45,
            )
        except subprocess.TimeoutExpired:
            # TimeoutExpired formats argv, which may contain a pairing capability.
            raise RuntimeError("ADB command timed out after 45 seconds; command/output withheld") from None
        if len(result.stdout) > MAX_RESULT:
            raise RuntimeError("ADB result exceeded the qualification size bound")
        if result.returncode and not allow_failure:
            # Do not print argv: pairing extras contain a single-use capability.
            raise RuntimeError(f"ADB command failed with exit {result.returncode}; command/output withheld")
        return result

    def remote(self, args, data=None, allow_failure=False):
        # Raw exec-in/out do not carry the remote exit status. -T requires shell-v2
        # and refuses legacy fallback; no PTY/escape handling may change payload bytes.
        return self.adb_command(["shell", "-T", "-e", "none", shlex.join(args)],
                                b"" if data is None else data, allow_failure)

    def private(self, args, data=None, allow_failure=False):
        # AOSP run-as parses --user after the package, before the command.
        return self.remote(["run-as", PACKAGE, "--user", "0", *args], data, allow_failure)

    def upload(self, name, data):
        if name not in {OWNER_FILE, "files/quality-request.json"}:
            raise RuntimeError("unexpected private output filename")
        self.private(["sh", "-c", "mkdir -p files && umask 077 && cat > " + shlex.quote(name)], data)
        if self.private(["cat", name]).stdout != data:
            raise RuntimeError("private upload readback differs; no request may be started")

    def build_guard(self):
        receipt = json.loads(self.receipt.read_text())
        current = source_state()
        if receipt.get("build_exit_code") != 0 or any(receipt.get(k) != current[k] for k in current):
            raise RuntimeError("missing/stale successful build receipt for current source")
        expected = sha(self.apk.read_bytes())
        if expected != receipt["apk_sha256"]:
            raise RuntimeError("APK changed after the recorded build")
        if receipt.get("kind") == "imported-hosted-build":
            for item in receipt["evidence_checks"]:
                if sha_path(checked_path(item["path"], True)) != item["sha256"]:
                    raise RuntimeError("imported hosted build evidence changed")
            for item in receipt["verified_downloads"]:
                if sha_path(checked_path(item["archive_path"], True)) != item["archive_sha256"]:
                    raise RuntimeError("verified hosted artifact archive changed")
        receipt = test_executable_guard(receipt, current)
        paths = self.remote(["pm", "path", "--user", "0", PACKAGE]).stdout.decode().splitlines()
        if len(paths) != 1 or not paths[0].startswith("package:"):
            raise RuntimeError("expected exactly one installed base APK")
        installed = self.remote(["cat", paths[0].removeprefix("package:")]).stdout
        if sha(installed) != expected:
            raise RuntimeError("installed APK differs from the source-qualified APK")
        return receipt

    def begin(self, command, extras=None):
        if command not in {"bootstrap", "join-device", "request"}:
            raise RuntimeError("command is outside the non-resetting qualification allowlist")
        request_id = uuid.uuid4().hex
        args = ["am", "start", "--user", "0", "-W", "-n", PACKAGE + "/.DebugCommandActivity",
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
            "if test -e " + OWNER_FILE + "; then cat " + OWNER_FILE + "; else exit 66; fi"],
            allow_failure=True)
        if result.returncode == 66 and not result.stdout and not result.stderr:
            files = self.private(["sh", "-c", "if test -d files; then ls -A files; fi"]).stdout.strip()
            if files:
                raise RuntimeError("unowned app-private files exist; refusing to adopt or reset this installation")
            self.upload(OWNER_FILE, json.dumps(wanted).encode())
        elif result.returncode != 0:
            raise RuntimeError("could not read or establish absence of the Android ownership marker")
        elif json.loads(result.stdout) != wanted:
            raise RuntimeError("Android installation belongs to another/unknown test fixture")
        identity = self.finish(self.begin("bootstrap"))
        fresh = identity.get("authenticated") is False
        if not fresh and identity.get("public_id") != public_id:
            raise RuntimeError("Android account does not match the owned synthetic fixture; refusing replacement")
        record = {"serial": self.serial, "android_user": 0, "fresh": fresh, "build": receipt,
                  "android_release": self.remote(["getprop", "ro.build.version.release"]).stdout.decode().strip(),
                  "android_sdk": self.remote(["getprop", "ro.build.version.sdk"]).stdout.decode().strip(),
                  "abi": self.remote(["getprop", "ro.product.cpu.abi"]).stdout.decode().strip()}
        write_json(self.evidence / "preflight.json", record)
        return record



def sha_path(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for data in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(data)
    return digest.hexdigest()


def github_json(endpoint):
    completed = subprocess.run(["gh", "api", endpoint], capture_output=True, timeout=45)
    if completed.returncode:
        raise RuntimeError("authenticated GitHub evidence read failed: " +
                           completed.stderr.decode(errors="replace")[:500])
    return json.loads(completed.stdout)


def hosted_artifact(record, kind, project="centeral", variant=None):
    matches = [item for item in record.get("artifacts", []) if item.get("kind") == kind
               and item.get("project") == project and (variant is None or item.get("variant") == variant)]
    if len(matches) != 1:
        raise RuntimeError("hosted receipt did not identify exactly one requested artifact")
    return matches[0]


def verify_downloaded_archive(archive_path, artifact_metadata, extracted, required):
    """Bind selected extracted files to GitHub's digest for the original ZIP."""
    import tarfile
    import zipfile
    expected_digest = artifact_metadata.get("digest", "")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", expected_digest):
        raise RuntimeError("GitHub artifact has no usable SHA-256 archive digest")
    if sha_path(archive_path) != expected_digest.removeprefix("sha256:"):
        raise RuntimeError("downloaded ZIP differs from authenticated GitHub artifact digest")
    wanted = {str(checked_path(name)): sha_path(checked_path(extracted / name)) for name in required}
    found = set()
    with zipfile.ZipFile(archive_path) as zipped:
        entries = [item for item in zipped.infolist() if not item.is_dir()]
        if len(entries) != 1 or not entries[0].filename.endswith(".tar.gz"):
            raise RuntimeError("expected one qualification tarball in GitHub artifact ZIP")
        with zipped.open(entries[0]) as stream, tarfile.open(fileobj=stream, mode="r|gz") as tar:
            for member in tar:
                if member.name not in wanted:
                    continue
                if member.name in found or not member.isfile():
                    raise RuntimeError("duplicate/non-file qualification archive member")
                found.add(member.name)
                local = checked_path(extracted / member.name)
                if member.size != local.stat().st_size:
                    raise RuntimeError("extracted artifact size differs from hosted archive")
                with tar.extractfile(member) as content:
                    digest = hashlib.sha256()
                    for block in iter(lambda: content.read(1024 * 1024), b""):
                        digest.update(block)
                if digest.hexdigest() != wanted[member.name]:
                    raise RuntimeError("extracted artifact differs from hosted archive")
    if found != set(wanted):
        raise RuntimeError("hosted artifact archive is missing required evidence")
    return {"artifact_id": artifact_metadata["id"], "artifact_name": artifact_metadata["name"],
            "archive_path": str(archive_path), "archive_sha256": expected_digest.split(":")[1]}


def verify_snapshot_locally(manifest):
    """Compare captured app bytes against the actual sibling repositories."""
    sibling_root = Path.cwd().parent
    digests = {name: hashlib.sha256() for name in SOURCE_PROJECTS}
    counts = dict.fromkeys(SOURCE_PROJECTS, 0)
    seen = set()
    for entry in sorted(manifest["files"], key=lambda item: item["path"]):
        relative = checked_path(entry["path"])
        if relative.parts[0] not in SOURCE_PROJECTS or len(relative.parts) < 2:
            raise RuntimeError("unexpected source project in hosted snapshot")
        if str(relative) in seen:
            raise RuntimeError("duplicate source entry in hosted snapshot")
        seen.add(str(relative))
        path = sibling_root / relative
        if any((sibling_root / part).is_symlink() for part in (relative, *relative.parents)):
            raise RuntimeError("local source traverses a symlink")
        if not path.is_file() or path.stat().st_size != entry["bytes"] or sha_path(path) != entry["sha256"]:
            raise RuntimeError("current local source differs from compiled snapshot: " + str(relative))
        project = relative.parts[0]
        name = Path(*relative.parts[1:]).as_posix()
        digests[project].update(name.encode() + b"\0" + bytes.fromhex(entry["sha256"]))
        counts[project] += 1
    current = source_state()
    for project in SOURCE_PROJECTS:
        state = current["source_repositories"][project]
        if (state["source_sha256"] != digests[project].hexdigest()
                or state["source_files"] != counts[project]):
            raise RuntimeError("local source inventory differs from hosted snapshot: " + project)
    return current


def import_hosted(android_root, linux_root, android_zip, linux_zip):
    roots = {"android": checked_path(android_root, True), "linux": checked_path(linux_root, True)}
    archives = {"android": checked_path(android_zip, True), "linux": checked_path(linux_zip, True)}
    raw = (roots["android"] / "source-snapshot.json").read_bytes()
    if raw != (roots["linux"] / "source-snapshot.json").read_bytes():
        raise RuntimeError("APK and physical test were built from different snapshots")
    manifest_sha = sha(raw)
    current = verify_snapshot_locally(json.loads(raw))
    receipts = {}
    selected = {}
    required = {}
    for platform, root in roots.items():
        build_name = "build/evidence/" + platform + "/hosted-build-receipt.json"
        cgroup_name = "build/evidence/" + platform + "/hosted-cgroup-receipt.json"
        build = json.loads(checked_path(root / build_name).read_text())
        cgroup = json.loads(checked_path(root / cgroup_name).read_text())
        inner = cgroup.get("inner", {})
        limits = inner.get("limits", {})
        if (build.get("schema") != "centeral-hosted-build-v1" or build.get("platform") != platform
                or build.get("status") != "success" or build.get("build_exit_code") != 0
                or build.get("source_before") != build.get("source_after")
                or build.get("source_before", {}).get("manifest_sha256") != manifest_sha
                or cgroup.get("status") != "success" or cgroup.get("systemd_run_exit_code") != 0
                or inner.get("status") != "success" or inner.get("command_exit_code") != 0
                or inner.get("resource_failures") != {}
                or limits.get("memory.max") != 6 * 1024 ** 3 or limits.get("memory.swap.max") != 0
                or limits.get("pids.max") != 512 or limits.get("cpu.max") != [200000, 100000]
                or inner.get("limits_after") != limits):
            raise RuntimeError("missing successful exact-source hard-cgroup hosted build evidence")
        receipts[platform] = build
        selected[platform] = hosted_artifact(build, "apk", variant="debug") if platform == "android" else hosted_artifact(build, "physical-test-executable")
        item = selected[platform]
        path = checked_path(root / checked_path(item["path"]), True)
        if path.stat().st_size != item["bytes"] or sha_path(path) != item["sha256"]:
            raise RuntimeError("downloaded build artifact differs from successful hosted receipt")
        required[platform] = ["source-snapshot.json", build_name, cgroup_name, item["path"]]
    origin = receipts["android"]["origin"]
    if origin != receipts["linux"]["origin"] or origin.get("kind") != "github-actions":
        raise RuntimeError("APK and physical test do not share the same hosted build origin")
    repository = os.environ.get("CENTERAL_HOSTED_REPOSITORY", "SmallThingz/centeral")
    if (not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository)
            or origin.get("repository") != repository
            or not re.fullmatch(r"[0-9a-f]{40}", origin.get("snapshot_commit", ""))
            or not re.fullmatch(r"[1-9][0-9]*", str(origin.get("run_id", "")))
            or not re.fullmatch(r"[1-9][0-9]*", str(origin.get("run_attempt", "")))):
        raise RuntimeError("invalid/unexpected hosted build origin")
    endpoint = "repos/" + repository + "/actions/runs/" + str(origin["run_id"])
    run = github_json(endpoint + "/attempts/" + str(origin["run_attempt"]))
    if (run.get("status") != "completed" or run.get("conclusion") != "success"
            or run.get("head_sha") != origin["snapshot_commit"]
            or str(run.get("run_attempt")) != str(origin["run_attempt"])
            or run.get("path") != ".github/workflows/runtime-build.yml"):
        raise RuntimeError("GitHub does not report this exact runtime workflow attempt as successful")
    remote_manifest = github_json("repos/" + repository + "/contents/source-snapshot.json?ref=" + origin["snapshot_commit"])
    if remote_manifest.get("encoding") != "base64" or base64.b64decode(remote_manifest["content"]) != raw:
        raise RuntimeError("downloaded source manifest differs from the authenticated GitHub commit")
    artifacts = github_json(endpoint + "/artifacts?per_page=100").get("artifacts", [])
    archive_records = []
    checks = []
    for platform, root in roots.items():
        name = "qualification-" + platform + "-" + origin["snapshot_commit"]
        matches = [item for item in artifacts if item.get("name") == name and not item.get("expired")]
        if len(matches) != 1:
            raise RuntimeError("GitHub did not identify one unexpired matching qualification artifact")
        archive_records.append(verify_downloaded_archive(archives[platform], matches[0], root, required[platform]))
        for name in required[platform]:
            path = checked_path(root / name, True)
            checks.append({"path": str(path), "sha256": sha_path(path)})
    apk, receipt, _ = locations()
    hosted_apk = checked_path(roots["android"] / selected["android"]["path"], True)
    if apk.resolve() != hosted_apk.resolve():
        raise RuntimeError("CENTERAL_ANDROID_APK must select the verified imported provider debug APK")
    proof_executable = checked_path(roots["linux"] / selected["linux"]["path"], True)
    record = {**current, "kind": "imported-hosted-build", "build_exit_code": 0,
              "apk_sha256": selected["android"]["sha256"], "build_origin": origin,
              "snapshot_manifest_sha256": manifest_sha, "local_view_head": current["head"],
              "physical_test_executable": str(proof_executable),
              "physical_test_sha256": selected["linux"]["sha256"],
              "verified_downloads": archive_records, "evidence_checks": checks,
              "imported_at_unix": time.time(), "local_build_performed": False}
    write_json(receipt, record)
    return record


def main():
    operation = sys.argv[1]
    if operation == "import-hosted":
        if len(sys.argv) != 6:
            raise RuntimeError("import-hosted requires android-root linux-root android-artifact.zip linux-artifact.zip")
        print(json.dumps(import_hosted(*sys.argv[2:])))
        return
    if operation == "fingerprint":
        print(json.dumps(source_state()))
        return
    if operation == "record-test-build":
        if len(sys.argv) < 4 or sys.argv[2] != "--":
            raise RuntimeError("record-test-build requires -- followed by the actual build-and-stage command")
        executable, receipt = test_build_locations()
        if executable.exists():
            raise RuntimeError("staged physical test already exists; refusing to certify a stale output")
        if executable == receipt:
            raise RuntimeError("physical test executable and receipt must have different paths")
        before = source_state()
        completed = subprocess.run(sys.argv[3:], check=True)
        executable = checked_test_executable(str(executable))
        digest = sha_path(executable)
        after = source_state()
        if before != after:
            raise RuntimeError("source changed during physical test build; no receipt recorded")
        record = {**after, "kind": "local-physical-test-build",
                  "physical_test_executable": str(executable), "physical_test_sha256": digest,
                  "build_exit_code": completed.returncode, "built_at_unix": time.time()}
        write_json(receipt, record)
        print(json.dumps(record))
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

