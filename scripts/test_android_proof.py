#!/usr/bin/env python3
"""No-device regressions for the physical qualification safety boundary."""
import importlib.util
import json
import io
import shlex
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from contextlib import redirect_stdout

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
        with self.assertRaises(RuntimeError):
            proof.checked_path("../escape", True)
        with self.assertRaises(RuntimeError):
            proof.checked_path(Path.cwd(), True)
        link = Path(self.temporary.name) / "link"
        link.symlink_to("missing")
        with self.assertRaises(RuntimeError):
            proof.checked_path(link / "result.json", True)

    def test_reset_or_secret_export_commands_are_never_admitted(self):
        android = FakeAndroid(self.evidence, [])
        for command in ("logout", "restore-account", "create-account", "export-secret"):
            with self.assertRaisesRegex(RuntimeError, "allowlist"):
                proof.Android.begin(android, command)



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
        state["source_repositories"] = {"centeral": dict(state), **{
            name: {"head": "a" * 40, "source_sha256": hashlib.sha256().hexdigest(), "source_files": 0}
            for name in ("centeralsync", "centeralssh")}}
        with patch.object(proof.Path, "cwd", return_value=local), \
                patch.object(proof, "source_state", return_value=state):
            self.assertEqual(proof.verify_snapshot_locally({"files": [entry]}), state)
            source.write_bytes(b"changed source")
            with self.assertRaisesRegex(RuntimeError, "current local source differs"):
                proof.verify_snapshot_locally({"files": [entry]})




class SourceGuardTests(unittest.TestCase):
    """Real tiny Git siblings exercise receipts without a compiler or device."""
    def setUp(self):
        parent = Path(".tmp/quality-20261006")
        parent.mkdir(parents=True, exist_ok=True)
        temporary = tempfile.TemporaryDirectory(prefix="source-guard-unit-", dir=parent)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        checkout = Path.cwd()
        self.main = self.root / "centeral"
        self.sources = {}
        for project, name in (
            ("centeral", "src/probe.rs"),
            ("centeralsync", "android/app/src/main/java/SyncRepository.kt"),
            ("centeralssh", "crates/process-wrap/src/lib.rs"),
        ):
            repo = self.root / project
            source = repo / name
            source.parent.mkdir(parents=True)
            source.write_bytes(b"original source\n")
            (repo / ".gitignore").write_text("/.tmp/\n/build/\n/target/\n")
            self.git(repo, "init", "-q")
            self.git(repo, "add", ".")
            self.git(repo, "-c", "user.name=Offline Fixture", "-c", "user.email=fixture@example.invalid",
                     "-c", "core.hooksPath=/dev/null", "commit", "-qm", "fixture", "--no-gpg-sign")
            self.sources[project] = source
        cwd = patch.object(proof.Path, "cwd", return_value=self.main)
        cwd.start()
        self.addCleanup(cwd.stop)
        self.android = object.__new__(proof.Android)
        self.android.apk = self.main / ".tmp/app.apk"
        self.android.apk.parent.mkdir()
        self.android.apk.write_bytes(b"synthetic apk")
        self.android.receipt = self.main / ".tmp/build.json"
        self.android.evidence = self.main / ".tmp/evidence"
        self.test_executable = self.main / ".tmp/artifacts/live_android_pairing"
        self.test_receipt = self.main / ".tmp/test-build.json"
        self.executable_relative = str(self.test_executable.relative_to(checkout))
        environment = patch.dict(proof.os.environ, {
            "CENTERAL_ANDROID_TEST_EXECUTABLE": self.executable_relative,
            "CENTERAL_ANDROID_TEST_BUILD_RECEIPT": str(self.test_receipt.relative_to(checkout)),
            "CENTERAL_ANDROID_RUNNING_TEST_EXECUTABLE": self.executable_relative,
        })
        environment.start()
        self.addCleanup(environment.stop)
        remote = patch.object(self.android, "remote", side_effect=[
            subprocess.CompletedProcess([], 0, b"package:/data/app/fixture/base.apk\n", b""),
            subprocess.CompletedProcess([], 0, b"synthetic apk", b""),
        ])
        self.remote = remote.start()
        self.addCleanup(remote.stop)

    def git(self, repo, *arguments):
        return subprocess.run(["git", *arguments], cwd=repo, check=True,
                              capture_output=True, timeout=10).stdout

    def record_build(self, code="pass"):
        # A harmless child stands in for the actual build command, never Cargo/Gradle.
        with patch.object(proof.sys, "argv", ["android-proof.py", "record-build", "--",
                                              sys.executable, "-c", code]), \
                patch.object(proof, "locations", return_value=(self.android.apk, self.android.receipt,
                                                              self.android.evidence)), \
                redirect_stdout(io.StringIO()):
            proof.main()

    def record_test_build(self, after_stage=""):
        code = (f"from pathlib import Path; p = Path({str(self.test_executable)!r}); "
                "p.parent.mkdir(parents=True, exist_ok=True); "
                "p.write_bytes(b'synthetic physical test'); p.chmod(0o700); " + after_stage)
        with patch.object(proof.sys, "argv", ["android-proof.py", "record-test-build", "--",
                                              sys.executable, "-c", code]), \
                redirect_stdout(io.StringIO()):
            proof.main()

    def test_successful_receipt_covers_all_siblings_and_user_zero_apk(self):
        self.record_build()
        self.record_test_build()
        receipt = self.android.build_guard()
        self.assertEqual(set(receipt["source_repositories"]), set(proof.SOURCE_PROJECTS))
        self.assertEqual(receipt["source_repositories"]["centeral"],
                         {key: receipt[key] for key in ("head", "source_sha256", "source_files")})
        self.assertEqual(self.remote.call_args_list[0].args[0],
                         ["pm", "path", "--user", "0", proof.PACKAGE])
        self.assertEqual(receipt["physical_test_build"]["physical_test_sha256"],
                         proof.sha_path(self.test_executable))

    def test_each_sibling_edit_addition_and_deletion_invalidates_receipt_before_adb(self):
        self.record_build()
        before = proof.source_state()
        for project in ("centeralsync", "centeralssh"):
            source = self.sources[project]
            original = source.read_bytes()
            extra = source.with_name("extra-source.rs")
            for change in ("edit", "add", "delete"):
                with self.subTest(project=project, change=change):
                    if change == "edit":
                        source.write_bytes(b"changed source")
                    elif change == "add":
                        extra.write_bytes(b"new compiled source")
                    else:
                        source.unlink()
                    self.assertEqual(proof.source_state()["source_sha256"], before["source_sha256"])
                    with self.assertRaisesRegex(RuntimeError, "stale"):
                        self.android.build_guard()
                    self.remote.assert_not_called()
                    source.write_bytes(original)
                    if extra.exists():
                        extra.unlink()

    def test_sibling_change_during_build_does_not_write_receipt(self):
        for project in ("centeralsync", "centeralssh"):
            with self.subTest(project=project):
                source = self.sources[project]
                original = source.read_bytes()
                with self.assertRaisesRegex(RuntimeError, "source changed during"):
                    self.record_build(f"from pathlib import Path; Path({str(source)!r}).write_bytes(b'changed')")
                self.assertFalse(self.android.receipt.exists())
                source.write_bytes(original)

    def test_failed_build_does_not_write_receipt(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.record_build("raise SystemExit(7)")
        self.assertFalse(self.android.receipt.exists())

    def test_legacy_main_only_receipt_is_rejected_before_adb(self):
        self.record_build()
        receipt = json.loads(self.android.receipt.read_text())
        del receipt["source_repositories"]
        proof.write_json(self.android.receipt, receipt)
        with self.assertRaisesRegex(RuntimeError, "stale"):
            self.android.build_guard()
        self.remote.assert_not_called()

    def test_final_guard_rejects_sibling_change_without_success_evidence(self):
        self.record_build()
        receipt = json.loads(self.android.receipt.read_text())
        proof.write_json(self.android.evidence / "preflight.json", {"build": receipt})
        self.sources["centeralsync"].write_bytes(b"changed after preflight")
        with patch.object(proof, "Android", return_value=self.android), \
                patch.object(proof.sys, "argv", ["android-proof.py", "verify"]), \
                self.assertRaisesRegex(RuntimeError, "stale"):
            proof.main()
        self.assertFalse((self.android.evidence / "source-guard.json").exists())
        self.remote.assert_not_called()

    def test_missing_or_symlinked_sibling_is_not_silently_omitted(self):
        sibling = self.root / "centeralsync"
        moved = self.root / "moved-sync"
        sibling.rename(moved)
        with self.assertRaisesRegex(RuntimeError, "source repository"):
            proof.source_state()
        sibling.symlink_to(moved, target_is_directory=True)
        with self.assertRaisesRegex(RuntimeError, "source repository"):
            proof.source_state()

    def test_generated_outputs_do_not_change_source_fingerprints(self):
        before = proof.source_state()
        for project in proof.SOURCE_PROJECTS:
            for name in (".tmp/evidence.json", "build/output.bin", "target/debug/output.bin"):
                output = self.root / project / name
                output.parent.mkdir(parents=True, exist_ok=True)
                output.write_bytes(b"generated")
        self.assertEqual(proof.source_state(), before)

    def test_hosted_snapshot_rejects_extra_sibling_source_inventory(self):
        entries = []
        for project in proof.SOURCE_PROJECTS:
            repo = self.root / project
            for name in self.git(repo, "ls-files").decode().splitlines():
                path = repo / name
                entries.append({"path": project + "/" + name, "bytes": path.stat().st_size,
                                "sha256": proof.sha_path(path)})
        manifest = {"files": entries}
        self.assertEqual(proof.verify_snapshot_locally(manifest), proof.source_state())
        (self.root / "centeralsync/extra.kt").write_bytes(b"not in compiled snapshot")
        with self.assertRaisesRegex(RuntimeError, "inventory differs.*centeralsync"):
            proof.verify_snapshot_locally(manifest)

    def test_activity_start_is_pinned_to_user_zero(self):
        self.android.evidence.mkdir()
        with patch.object(self.android, "remote", return_value=
                          subprocess.CompletedProcess([], 0, b"Status: ok\n", b"")) as remote:
            self.android.begin("bootstrap")
        self.assertEqual(remote.call_args.args[0][:7],
                         ["am", "start", "--user", "0", "-W", "-n", proof.PACKAGE + "/.DebugCommandActivity"])

    def test_failed_test_build_cannot_record_staged_output(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.record_test_build("raise SystemExit(7)")
        self.assertFalse(self.test_receipt.exists())

    def test_preexisting_staged_test_is_not_recertified(self):
        self.record_test_build()
        before = self.test_receipt.read_bytes()
        with self.assertRaisesRegex(RuntimeError, "stale output"):
            self.record_test_build()
        self.assertEqual(self.test_receipt.read_bytes(), before)

    def test_test_build_detects_each_sibling_change_during_command(self):
        for project in proof.SOURCE_PROJECTS:
            with self.subTest(project=project):
                source = self.sources[project]
                original = source.read_bytes()
                with self.assertRaisesRegex(RuntimeError, "source changed during physical"):
                    self.record_test_build(f"Path({str(source)!r}).write_bytes(b'changed')")
                self.assertFalse(self.test_receipt.exists())
                self.test_executable.unlink()
                source.write_bytes(original)

    def test_fresh_apk_cannot_use_test_built_from_old_sibling_source(self):
        self.record_test_build()
        self.sources["centeralsync"].write_bytes(b"new source for apk")
        self.record_build()
        with self.assertRaisesRegex(RuntimeError, "stale.*physical test"):
            self.android.build_guard()
        self.remote.assert_not_called()

    def test_missing_and_legacy_test_receipts_fail_before_adb(self):
        self.record_build()
        with self.assertRaises(FileNotFoundError):
            self.android.build_guard()
        self.record_test_build()
        record = json.loads(self.test_receipt.read_text())
        del record["source_repositories"]
        proof.write_json(self.test_receipt, record)
        with self.assertRaisesRegex(RuntimeError, "stale.*physical test"):
            self.android.build_guard()
        self.remote.assert_not_called()

    def test_running_executable_must_be_reported_independently_of_staging_selection(self):
        self.record_build()
        self.record_test_build()
        with patch.dict(proof.os.environ):
            del proof.os.environ["CENTERAL_ANDROID_RUNNING_TEST_EXECUTABLE"]
            with self.assertRaises(KeyError):
                self.android.build_guard()
        self.remote.assert_not_called()

    def test_different_running_path_is_rejected_even_with_identical_bytes(self):
        self.record_build()
        self.record_test_build()
        other = self.test_executable.with_name("other-test")
        other.write_bytes(self.test_executable.read_bytes())
        other.chmod(0o700)
        with patch.dict(proof.os.environ, {
                "CENTERAL_ANDROID_RUNNING_TEST_EXECUTABLE": str(Path(self.executable_relative).with_name("other-test"))}), \
                self.assertRaisesRegex(RuntimeError, "running physical test differs"):
            self.android.build_guard()
        self.remote.assert_not_called()

    def test_replaced_executable_fails_final_guard_without_completion_evidence(self):
        self.record_build()
        self.record_test_build()
        before = self.android.build_guard()
        proof.write_json(self.android.evidence / "preflight.json", {"build": before})
        self.remote.reset_mock()
        self.test_executable.write_bytes(b"replacement executable")
        with patch.object(proof, "Android", return_value=self.android), \
                patch.object(proof.sys, "argv", ["android-proof.py", "verify"]), \
                self.assertRaisesRegex(RuntimeError, "running physical test differs"):
            proof.main()
        self.assertFalse((self.android.evidence / "source-guard.json").exists())
        self.remote.assert_not_called()

    def test_final_guard_rejects_replaced_test_receipt_even_for_identical_binary(self):
        self.record_build()
        self.record_test_build()
        before = self.android.build_guard()
        proof.write_json(self.android.evidence / "preflight.json", {"build": before})
        record = json.loads(self.test_receipt.read_text())
        record["built_at_unix"] += 1
        proof.write_json(self.test_receipt, record)
        self.remote.side_effect = [
            subprocess.CompletedProcess([], 0, b"package:/data/app/fixture/base.apk\n", b""),
            subprocess.CompletedProcess([], 0, b"synthetic apk", b""),
        ]
        with patch.object(proof, "Android", return_value=self.android), \
                patch.object(proof.sys, "argv", ["android-proof.py", "verify"]), \
                self.assertRaisesRegex(RuntimeError, "build evidence changed"):
            proof.main()
        self.assertFalse((self.android.evidence / "source-guard.json").exists())

    def test_test_executable_rejects_escape_symlink_directory_and_nonexecutable(self):
        for path in ("../outside", str(self.test_executable), "src/probe.rs"):
            with self.subTest(path=path), self.assertRaises(RuntimeError):
                proof.checked_test_executable(path)
        self.test_executable.parent.mkdir()
        self.test_executable.symlink_to(self.sources["centeral"])
        with self.assertRaisesRegex(RuntimeError, "symlink"):
            proof.checked_test_executable(self.executable_relative)
        self.test_executable.unlink()
        self.test_executable.mkdir()
        with self.assertRaisesRegex(RuntimeError, "regular executable"):
            proof.checked_test_executable(self.executable_relative)
        self.test_executable.rmdir()
        self.test_executable.write_bytes(b"not executable")
        self.test_executable.chmod(0o600)
        with self.assertRaisesRegex(RuntimeError, "regular executable"):
            proof.checked_test_executable(self.executable_relative)

    def test_hosted_guard_uses_authenticated_executable_without_local_receipt(self):
        self.record_build()
        self.record_test_build()
        test_build = json.loads(self.test_receipt.read_text())
        self.test_receipt.unlink()
        hosted = json.loads(self.android.receipt.read_text())
        hosted.update(kind="imported-hosted-build", evidence_checks=[], verified_downloads=[],
                      physical_test_executable=test_build["physical_test_executable"],
                      physical_test_sha256=test_build["physical_test_sha256"])
        proof.write_json(self.android.receipt, hosted)
        self.assertEqual(self.android.build_guard(), hosted)
        self.remote.reset_mock()
        self.test_executable.write_bytes(b"replaced hosted executable")
        with self.assertRaisesRegex(RuntimeError, "running physical test differs"):
            self.android.build_guard()
        self.remote.assert_not_called()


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
            self.assertEqual(command[:4], ["run-as", proof.PACKAGE, "--user", "0"])
            command = command[4:]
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

