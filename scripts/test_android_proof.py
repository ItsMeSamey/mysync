#!/usr/bin/env python3
"""No-device regressions for the physical qualification safety boundary."""
import importlib.util
import io
import json
import shlex
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("android_proof", Path(__file__).with_name("android-proof.py"))
proof = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(proof)


class FakeAndroid(proof.Android):
    def __init__(self, evidence, replies, identity=None):
        self.owner = "a" * 32
        self.serial = "test-device"
        self.evidence = evidence
        self.replies = list(replies)
        self.identity = identity
        self.uploads = []
        self.commands = []

    def build_guard(self):
        return {"source_sha256": "b" * 64, "apk_sha256": "c" * 64, "build_exit_code": 0}

    def private(self, args, data=None, allow_failure=False):
        reply = self.replies.pop(0)
        # The fixture token represents verified remote absence, not file contents.
        return subprocess.CompletedProcess(args, 66 if reply == b"MISSING" else 0,
                                           b"" if reply == b"MISSING" else reply, b"")

    def remote(self, args, data=None, allow_failure=False):
        return subprocess.CompletedProcess(args, 0, b"test\n", b"")

    def upload(self, name, data):
        self.uploads.append((name, data))

    def begin(self, command, extras=None):
        self.commands.append(command)
        return "d" * 32

    def finish(self, request_id, timeout=120):
        return self.identity


class SafetyTests(unittest.TestCase):
    def setUp(self):
        root = Path(".tmp/quality-20261006")
        root.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="harness-unit-", dir=root)
        self.addCleanup(self.temporary.cleanup)
        self.evidence = Path(self.temporary.name) / "evidence"
        self.public = "e" * 64
        self.owner = json.dumps({
            "owner": "a" * 32, "account_public_id": self.public,
            "purpose": "centeral-physical-quality",
        }).encode()

    def test_populated_unowned_installation_is_not_adopted(self):
        android = FakeAndroid(self.evidence, [b"MISSING", b"account.json\n"])
        with self.assertRaisesRegex(RuntimeError, "unowned"):
            android.prepare(self.public)
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, [])

    def test_foreign_owner_is_not_overwritten(self):
        android = FakeAndroid(self.evidence, [b'{"owner":"someone-else"}'])
        with self.assertRaisesRegex(RuntimeError, "another/unknown"):
            android.prepare(self.public)
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, [])

    def test_owned_marker_does_not_authorize_replacing_another_account(self):
        android = FakeAndroid(self.evidence, [self.owner],
                              {"authenticated": True, "public_id": "f" * 64})
        with self.assertRaisesRegex(RuntimeError, "refusing replacement"):
            android.prepare(self.public)
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, ["bootstrap"])

    def test_empty_fresh_installation_is_claimed_without_account_reset(self):
        android = FakeAndroid(self.evidence, [b"MISSING", b""], {"authenticated": False})
        result = android.prepare(self.public)
        self.assertTrue(result["fresh"])
        self.assertEqual(android.uploads, [(proof.OWNER_FILE, self.owner)])
        self.assertEqual(android.commands, ["bootstrap"])

    def test_owned_matching_account_can_be_reused_without_reset(self):
        android = FakeAndroid(self.evidence, [self.owner],
                              {"authenticated": True, "public_id": self.public})
        result = android.prepare(self.public)
        self.assertFalse(result["fresh"])
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, ["bootstrap"])

    def test_stale_completion_cannot_satisfy_current_command(self):
        self.evidence.mkdir()
        stale = json.dumps({"request_id": "0" * 32, "ok": True, "value": "{}"}).encode()
        current = json.dumps({"request_id": "d" * 32, "ok": True, "value": '{"ready":true}'}).encode()
        android = FakeAndroid(self.evidence, [stale, current])
        with patch.object(proof.time, "sleep"):
            result = proof.Android.finish(android, "d" * 32)
        self.assertEqual(result, {"ready": True})
        self.assertEqual(android.replies, [])
        self.assertTrue((self.evidence / ("d" * 32 + ".completed.json")).is_file())

    def test_correlated_failure_is_not_ignored(self):
        self.evidence.mkdir()
        failure = json.dumps({"request_id": "d" * 32, "ok": False, "error": "provider failed"}).encode()
        android = FakeAndroid(self.evidence, [failure])
        with self.assertRaisesRegex(RuntimeError, "provider failed"):
            proof.Android.finish(android, "d" * 32)

    def test_artifact_paths_reject_escape_and_symlink(self):
        relative_error = "^paths must be repository-relative without parent traversal$"
        with self.assertRaisesRegex(RuntimeError, relative_error):
            proof.checked_path("../escape", True)
        with self.assertRaisesRegex(RuntimeError, relative_error):
            proof.checked_path(Path.cwd(), True)
        root = Path(self.temporary.name).relative_to(Path.cwd())
        self.assertEqual(root.parts[0], ".tmp")
        ordinary = root / "ordinary" / "result.json"
        self.assertEqual(proof.checked_path(ordinary, True), ordinary)
        link = root / "link"
        link.symlink_to("missing")
        with self.assertRaisesRegex(RuntimeError, "^qualification paths must not traverse symlinks$"):
            proof.checked_path(link / "result.json", True)

    def test_reset_or_secret_export_commands_are_never_admitted(self):
        android = FakeAndroid(self.evidence, [])
        for command in ("logout", "restore-account", "create-account", "export-secret"):
            with self.assertRaisesRegex(RuntimeError, "allowlist"):
                proof.Android.begin(android, command)




    def test_begin_rejects_reserved_control_extras_before_dispatch(self):
        for command in ("bootstrap", "join-device", "request"):
            for extras in ({"command": "fixture-command"}, {"request_id": "fixture-id"},
                           [], "fixture-not-an-object"):
                android = FakeAndroid(self.evidence, [])
                with patch.object(proof.uuid, "uuid4", side_effect=AssertionError(
                        "request identity allocated before extras validation")) as allocate, \
                        patch.object(android, "remote", side_effect=AssertionError(
                            "transport reached before extras validation")) as remote, \
                        patch.object(proof, "write_json", side_effect=AssertionError(
                            "receipt written before extras validation")) as write:
                    with self.assertRaisesRegex(RuntimeError, "extras must be an object"):
                        proof.Android.begin(android, command, extras)
                allocate.assert_not_called()
                remote.assert_not_called()
                write.assert_not_called()

    def test_begin_preserves_legitimate_extras_and_host_fields(self):
        request_id = "d" * 32
        for command, extras in (
            ("bootstrap", None),
            ("join-device", {"invite_base64": "Zml4dHVyZQ==", "device_name": "Fixture device"}),
            ("request", {"app_id": "com.centeral.fixture", "request_file": "fixture.json"}),
        ):
            android = FakeAndroid(self.evidence, [])
            original = None if extras is None else dict(extras)
            with patch.object(proof.uuid, "uuid4") as allocate, \
                    patch.object(android, "remote", return_value=subprocess.CompletedProcess(
                        [], 0, b"", b"")) as remote:
                allocate.return_value.hex = request_id
                self.assertEqual(proof.Android.begin(android, command, extras), request_id)
            expected = ["am", "start", "-W", "-n", proof.PACKAGE + "/.DebugCommandActivity",
                        "--es", "command", command, "--es", "request_id", request_id]
            for key, value in (extras or {}).items():
                expected += ["--es", key, str(value)]
            remote.assert_called_once_with(expected)
            self.assertEqual(extras, original)
            pending = json.loads((self.evidence / (request_id + ".pending.json")).read_text())
            self.assertEqual(pending["request_id"], request_id)
            self.assertEqual(pending["command"], command)



    def test_begin_entry_rejects_reserved_extras_before_dispatch(self):
        for reserved in ("command", "request_id"):
            spec = Path(self.temporary.name) / "begin.json"
            spec.write_text(json.dumps({"command": "bootstrap",
                                        "extras": {reserved: "fixture-value"}}))
            self.assertEqual(spec.relative_to(Path.cwd()).parts[0], ".tmp")
            android = FakeAndroid(self.evidence, [])
            android.begin = proof.Android.begin.__get__(android)
            with patch.object(proof, "Android", return_value=android), \
                    patch.object(proof.sys, "argv", ["android-proof.py", "begin", str(spec.relative_to(Path.cwd()))]), \
                    patch.object(proof.sys, "stdout", io.StringIO()) as output, \
                    patch.object(proof.uuid, "uuid4", side_effect=AssertionError(
                        "entry allocated request identity before validating extras")) as allocate, \
                    patch.object(android, "remote", side_effect=AssertionError(
                        "entry reached transport before validating extras")) as remote:
                with self.assertRaisesRegex(RuntimeError, "reserved command or request_id"):
                    proof.main()
            allocate.assert_not_called()
            remote.assert_not_called()
            self.assertEqual(output.getvalue(), "")
            self.assertFalse(self.evidence.exists())

    def test_begin_entry_encodes_pairing_data_and_keeps_correlation(self):
        spec = Path(self.temporary.name) / "begin.json"
        data = json.dumps({"command": "join-device", "invite": "fixture-invite",
                           "extras": {"device_name": "Fixture device", "platform": "fixture"}})
        spec.write_text(data)
        self.assertEqual(spec.relative_to(Path.cwd()).parts[0], ".tmp")
        android = FakeAndroid(self.evidence, [])
        android.begin = proof.Android.begin.__get__(android)
        request_id = "d" * 32
        with patch.object(proof, "Android", return_value=android), \
                patch.object(proof.sys, "argv", ["android-proof.py", "begin", str(spec.relative_to(Path.cwd()))]), \
                patch.object(proof.sys, "stdout", io.StringIO()) as output, \
                patch.object(proof.uuid, "uuid4") as allocate, \
                patch.object(android, "remote", return_value=subprocess.CompletedProcess(
                    [], 0, b"", b"")) as remote:
            allocate.return_value.hex = request_id
            proof.main()
        remote.assert_called_once_with([
            "am", "start", "-W", "-n", proof.PACKAGE + "/.DebugCommandActivity",
            "--es", "command", "join-device", "--es", "request_id", request_id,
            "--es", "device_name", "Fixture device", "--es", "platform", "fixture",
            "--es", "invite_base64", "Zml4dHVyZS1pbnZpdGU=",
        ])
        self.assertEqual(output.getvalue(),
                         json.dumps({"request_id": request_id}, separators=(",", ":")) + "\n")
        pending = json.loads((self.evidence / (request_id + ".pending.json")).read_text())
        self.assertEqual(pending["command"], "join-device")
        self.assertEqual(pending["request_id"], request_id)
        self.assertEqual(spec.read_text(), data)


class HostedImportTests(unittest.TestCase):
    def setUp(self):
        import base64
        import io
        import tarfile
        import zipfile
        parent = Path(".tmp/quality-20261006")
        parent.mkdir(parents=True, exist_ok=True)
        temporary = tempfile.TemporaryDirectory(prefix="hosted-import-unit-", dir=parent)
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name).resolve().relative_to(Path.cwd())
        self.raw = json.dumps({"files": [], "projects": {}, "auxiliary_files": []}).encode()
        self.origin = {"kind": "github-actions", "repository": "SmallThingz/centeral",
                       "snapshot_commit": "b" * 40, "run_id": "22", "run_attempt": "1",
                       "run_url": "https://github.com/SmallThingz/centeral/actions/runs/22"}
        self.current = {"head": "a" * 40, "source_sha256": "c" * 64, "source_files": 1}
        self.roots = {}
        self.archives = {}
        self.metadata = []
        self.paths = {}
        for index, platform in enumerate(("android", "linux"), 1):
            root = self.base / platform
            root.mkdir()
            self.roots[platform] = root
            (root / "source-snapshot.json").write_bytes(self.raw)
            artifact_name = "build/evidence/" + platform + "/artifacts/" + ("app-debug.apk" if platform == "android" else "live_android_pairing")
            executable = root / artifact_name
            executable.parent.mkdir(parents=True)
            executable.write_bytes(b"synthetic artifact " + platform.encode())
            self.paths[platform] = executable
            artifact = {"path": artifact_name, "bytes": executable.stat().st_size,
                        "sha256": proof.sha_path(executable), "project": "centeral",
                        "kind": "apk" if platform == "android" else "physical-test-executable"}
            if platform == "android":
                artifact["variant"] = "debug"
            source = {"manifest_sha256": proof.sha(self.raw)}
            build = {"schema": "centeral-hosted-build-v1", "platform": platform, "status": "success",
                     "build_exit_code": 0, "source_before": source, "source_after": source,
                     "origin": self.origin, "artifacts": [artifact]}
            limits = {"memory.max": 6 * 1024 ** 3, "memory.swap.max": 0,
                      "pids.max": 512, "cpu.max": [200000, 100000]}
            group = {"status": "success", "systemd_run_exit_code": 0,
                     "inner": {"status": "success", "command_exit_code": 0, "resource_failures": {},
                               "limits": limits, "limits_after": limits}}
            proof.write_json(root / ("build/evidence/" + platform + "/hosted-build-receipt.json"), build)
            proof.write_json(root / ("build/evidence/" + platform + "/hosted-cgroup-receipt.json"), group)
            stream = io.BytesIO()
            with tarfile.open(fileobj=stream, mode="w:gz") as tar:
                for path in sorted(root.rglob("*")):
                    if path.is_file():
                        tar.add(path, arcname=str(path.relative_to(root)))
            archive = self.base / (platform + ".zip")
            with zipfile.ZipFile(archive, "w") as zipped:
                zipped.writestr("qualification-" + platform + ".tar.gz", stream.getvalue())
            self.archives[platform] = archive
            self.metadata.append({"id": index, "name": "qualification-" + platform + "-" + self.origin["snapshot_commit"],
                                  "digest": "sha256:" + proof.sha_path(archive), "expired": False})
        self.run = {"status": "completed", "conclusion": "success", "run_attempt": 1,
                    "head_sha": self.origin["snapshot_commit"], "path": ".github/workflows/runtime-build.yml"}
        self.remote_manifest = {"encoding": "base64", "content": base64.b64encode(self.raw).decode()}
        self.receipt = self.base / "imported.json"

    def api(self, endpoint):
        if "/contents/" in endpoint:
            return self.remote_manifest
        if "/artifacts?" in endpoint:
            return {"artifacts": self.metadata}
        return self.run

    def invoke(self):
        with patch.object(proof, "verify_snapshot_locally", return_value=self.current), \
                patch.object(proof, "github_json", side_effect=self.api), \
                patch.object(proof, "locations", return_value=(self.paths["android"], self.receipt, self.base / "future-runtime")):
            return proof.import_hosted(self.roots["android"], self.roots["linux"],
                                       self.archives["android"], self.archives["linux"])

    def test_success_preserves_distinct_local_and_actual_build_origins(self):
        result = self.invoke()
        self.assertFalse(result["local_build_performed"])
        self.assertEqual(result["head"], self.current["head"])
        self.assertEqual(result["build_origin"]["snapshot_commit"], self.origin["snapshot_commit"])
        self.assertNotEqual(result["head"], result["build_origin"]["snapshot_commit"])
        self.assertEqual(result["physical_test_sha256"], proof.sha_path(self.paths["linux"]))

    def test_failed_real_run_cannot_certify_a_success_receipt(self):
        self.run["conclusion"] = "failure"
        with self.assertRaisesRegex(RuntimeError, "GitHub does not report"):
            self.invoke()
        self.assertFalse(self.receipt.exists())

    def test_tampered_original_zip_is_rejected(self):
        with self.archives["android"].open("ab") as stream:
            stream.write(b"tamper")
        with self.assertRaisesRegex(RuntimeError, "authenticated GitHub artifact digest"):
            self.invoke()
        self.assertFalse(self.receipt.exists())

    def test_stale_or_modified_test_binary_is_rejected(self):
        self.paths["linux"].write_bytes(b"other binary")
        with self.assertRaisesRegex(RuntimeError, "differs from successful hosted receipt"):
            self.invoke()

    def test_fabricated_local_success_cannot_relabel_an_old_apk(self):
        self.paths["android"].write_bytes(b"arbitrary apk")
        receipt_path = self.roots["android"] / "build/evidence/android/hosted-build-receipt.json"
        record = json.loads(receipt_path.read_text())
        record["artifacts"][0].update(bytes=self.paths["android"].stat().st_size,
                                       sha256=proof.sha_path(self.paths["android"]))
        proof.write_json(receipt_path, record)
        with self.assertRaisesRegex(RuntimeError, "differs from hosted archive"):
            self.invoke()

    def test_remote_commit_manifest_must_match_downloaded_manifest(self):
        import base64
        self.remote_manifest["content"] = base64.b64encode(b"different manifest").decode()
        with self.assertRaisesRegex(RuntimeError, "authenticated GitHub commit"):
            self.invoke()

    def test_local_source_change_is_rejected_before_import(self):
        with patch.object(proof, "verify_snapshot_locally", side_effect=RuntimeError("changed current source")), \
                self.assertRaisesRegex(RuntimeError, "changed current source"):
            proof.import_hosted(self.roots["android"], self.roots["linux"],
                                self.archives["android"], self.archives["linux"])
        self.assertFalse(self.receipt.exists())

    def test_local_snapshot_verifier_checks_actual_bytes_and_inventory(self):
        import hashlib
        local = (self.base / "repositories/centeral").resolve()
        source = local / "src/probe.rs"
        source.parent.mkdir(parents=True)
        source.write_bytes(b"current source")
        entry = {"path": "centeral/src/probe.rs", "bytes": source.stat().st_size,
                 "sha256": proof.sha_path(source)}
        digest = hashlib.sha256(b"src/probe.rs\0" + bytes.fromhex(entry["sha256"])).hexdigest()
        state = {"head": "a" * 40, "source_sha256": digest, "source_files": 1}
        with patch.object(proof.Path, "cwd", return_value=local), \
                patch.object(proof, "source_state", return_value=state):
            self.assertEqual(proof.verify_snapshot_locally({"files": [entry]}), state)
            source.write_bytes(b"changed source")
            with self.assertRaisesRegex(RuntimeError, "current local source differs"):
                proof.verify_snapshot_locally({"files": [entry]})




class RemoteStatusTests(unittest.TestCase):
    """A local shell fixture models the documented raw-exec status loss, no ADB."""
    def setUp(self):
        parent = Path(".tmp/quality-20261006")
        parent.mkdir(parents=True, exist_ok=True)
        self.tmp = tempfile.TemporaryDirectory(prefix="adb-status-unit-", dir=parent)
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.android = object.__new__(proof.Android)
        self.android.adb = "fake-adb"
        self.android.serial = "OFFLINE_TEST"
        self.real_run = subprocess.run
        self.calls = []
        mocked = patch.object(proof.subprocess, "run", side_effect=self.fake_adb)
        mocked.start()
        self.addCleanup(mocked.stop)

    def fake_adb(self, argv, input=None, capture_output=None, timeout=None):
        self.assertEqual(argv[:3], ["fake-adb", "-s", "OFFLINE_TEST"])
        self.calls.append((argv, input))
        protocol = argv[3]
        self.assertIn(protocol, ("shell", "exec-in", "exec-out"))
        if protocol == "shell":
            self.assertEqual(argv[4:7], ["-T", "-e", "none"])
        command = shlex.split(argv[-1])
        if command[:1] == ["run-as"]:
            self.assertEqual(command[1], proof.PACKAGE)
            command = command[2:]
        result = self.real_run(["sh", "-c", shlex.join(command)], input=input,
                               capture_output=True, timeout=2, cwd=self.root)
        if protocol != "shell":
            # AOSP exec-out merges streams and exec-in does not read remote output;
            # both return zero after a connected stream, even on remote failure.
            return subprocess.CompletedProcess(argv, 0,
                result.stdout + result.stderr if protocol == "exec-out" else b"", b"")
        return subprocess.CompletedProcess(argv, result.returncode, result.stdout, result.stderr)

    def test_missing_private_file_has_remote_failure_and_separate_stderr(self):
        result = self.android.private(["cat", "missing"], allow_failure=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, b"")
        self.assertIn(b"missing", result.stderr)

    def test_required_remote_failure_stops_with_no_command_or_output_disclosure(self):
        with self.assertRaisesRegex(RuntimeError, "exit 73") as caught:
            self.android.private(["sh", "-c", "printf 'synthetic-sensitive' >&2; exit 73"])
        self.assertNotIn("synthetic-sensitive", str(caught.exception))
        self.assertEqual(len(self.calls), 1)

    def test_binary_stdin_stdout_and_quoted_arguments_are_exact(self):
        payload = bytes(range(256)) * 3 + b"\r\n~.\n\x00last"
        result = self.android.private(["cat"], data=payload)
        self.assertEqual(result.stdout, payload)
        self.assertEqual(result.stderr, b"")
        literal = "space ' quote $() `literal` ; *"
        result = self.android.private(["printf", "%s", literal])
        self.assertEqual(result.stdout, literal.encode())
        self.assertEqual(self.calls[-1][1], b"")

    def test_upload_reads_back_exact_bytes(self):
        data = b'{"operation":"synthetic"}\n'
        self.android.upload("files/quality-request.json", data)
        self.assertEqual((self.root / "files/quality-request.json").read_bytes(), data)
        self.assertEqual(len(self.calls), 2)

    def test_failed_upload_stops_before_readback_or_request(self):
        (self.root / "files").write_bytes(b"synthetic blocker")
        with self.assertRaises(RuntimeError):
            self.android.upload("files/quality-request.json", b"new request")
        self.assertEqual(len(self.calls), 1)

    def test_upload_readback_mismatch_is_rejected(self):
        with patch.object(self.android, "private", side_effect=[
                subprocess.CompletedProcess([], 0, b"", b""),
                subprocess.CompletedProcess([], 0, b"old request", b"")]):
            with self.assertRaisesRegex(RuntimeError, "readback differs"):
                self.android.upload("files/quality-request.json", b"new request")

    def test_owner_marker_literal_missing_is_not_adopted(self):
        (self.root / "files").mkdir()
        (self.root / proof.OWNER_FILE).write_bytes(b"MISSING")
        self.android.owner = "a" * 32
        self.android.evidence = self.root / "evidence"
        with patch.object(self.android, "build_guard", return_value={}), \
                patch.object(self.android, "upload") as upload, \
                patch.object(self.android, "begin") as begin:
            with self.assertRaises(ValueError):
                self.android.prepare("e" * 64)
        upload.assert_not_called()
        begin.assert_not_called()
        self.assertEqual((self.root / proof.OWNER_FILE).read_bytes(), b"MISSING")

    def test_timeout_does_not_disclose_command_or_captured_output(self):
        secret = "synthetic-single-use-capability"
        expired = subprocess.TimeoutExpired(["fake-adb", "--es", "invite", secret], 45,
                                            output=secret.encode(), stderr=secret.encode())
        with patch.object(proof.subprocess, "run", side_effect=expired) as run:
            with self.assertRaisesRegex(RuntimeError, "timed out") as caught:
                self.android.remote(["am", "start", "--es", "invite", secret])
        self.assertNotIn(secret, str(caught.exception))
        self.assertTrue(caught.exception.__suppress_context__)
        self.assertEqual(run.call_count, 1)

    def test_unsupported_shell_v2_never_falls_back_to_raw_exec(self):
        with patch.object(proof.subprocess, "run", return_value=
                subprocess.CompletedProcess([], 1, b"", b"device only supports allocating a pty")) as run:
            with self.assertRaises(RuntimeError):
                self.android.private(["cat", "missing"])
        self.assertEqual(run.call_count, 1)
        self.assertEqual(run.call_args.args[0][3:7], ["shell", "-T", "-e", "none"])


if __name__ == "__main__":
    unittest.main()

