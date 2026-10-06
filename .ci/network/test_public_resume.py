"""Offline evidence/tampering checks. No worker, namespace, API or subprocess launch."""
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import stat
import tempfile
import types
import unittest
from unittest import mock
import zipfile

HERE = Path(__file__).resolve().parent


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


resume = load_module("tested_public_resume", HERE / "public_resume.py")
NETWORK = HERE / "network_qualify.py"
if not NETWORK.exists():
    NETWORK = HERE.parent / "network-preparation/network_qualify.py"
network = load_module("tested_prior_network_helpers", NETWORK)


class OriginAndArchiveTests(unittest.TestCase):
    def setUp(self):
        self.origin, _ = resume.read_origin(network)

    def metadata(self):
        origin = self.origin
        run = {"id": origin["run_id"], "run_attempt": origin["run_attempt"], "head_sha": origin["launcher_commit"],
               "path": ".github/workflows/network-build.yml", "status": "completed", "conclusion": "failure",
               "repository": {"full_name": origin["repository"]}}
        artifact = {"id": origin["artifact_id"], "name": origin["artifact_name"], "size_in_bytes": origin["archive_bytes"],
                    "digest": "sha256:" + origin["archive_sha256"], "expired": False,
                    "workflow_run": {"id": origin["run_id"], "head_sha": origin["launcher_commit"]}}
        return run, artifact

    def test_accepts_exact_failed_attempt_with_pinned_artifact(self):
        resume.validate_metadata(self.origin, *self.metadata())
        self.assertEqual(resume.semantics(NETWORK), self.origin["public_semantics"])

    def test_rejects_replacement_attempt_digest_and_expired_artifact(self):
        for target, key, value in ((0, "run_attempt", 2), (0, "head_sha", "0" * 40),
                                   (1, "digest", "sha256:" + "0" * 64), (1, "expired", True),
                                   (1, "size_in_bytes", resume.MAX_ARCHIVE + 1)):
            with self.subTest(key=key):
                metadata = self.metadata()
                metadata[target][key] = value
                with self.assertRaises(RuntimeError):
                    resume.validate_metadata(self.origin, *metadata)

    def test_refuses_nonhosted_before_any_api_or_download(self):
        with mock.patch.dict(resume.os.environ, {}, clear=True), mock.patch.object(network, "api") as api:
            with self.assertRaisesRegex(RuntimeError, "hosted Linux only"):
                resume.import_public_passes(HERE, HERE, {}, network)
            api.assert_not_called()

    def test_rejects_traversal_symlink_collision_and_expansion(self):
        for case in ("traversal", "symlink", "collision", "large"):
            with self.subTest(case=case), tempfile.TemporaryDirectory(dir=HERE, prefix="public-test-") as temporary:
                root = Path(temporary)
                archive = root / "bad.zip"
                with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as zipped:
                    if case == "traversal":
                        zipped.writestr("../escape", b"bad")
                    elif case == "symlink":
                        info = zipfile.ZipInfo("network-result.json")
                        info.create_system = 3
                        info.external_attr = (stat.S_IFLNK | 0o777) << 16
                        zipped.writestr(info, b"elsewhere")
                    elif case == "collision":
                        zipped.writestr("network-result.json", b"{}")
                        zipped.writestr("NETWORK-RESULT.JSON", b"{}")
                    else:
                        zipped.writestr("network-result.json", b"x" * (resume.MAX_MEMBER + 1))
                origin = {**self.origin, "archive_bytes": archive.stat().st_size, "archive_sha256": network.sha(archive)}
                with self.assertRaises(RuntimeError):
                    resume.extract_selected(archive, root / "out", origin, network)
                self.assertFalse((root / "escape").exists())


class RetainedArtifactTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.prior = HERE.parents[1] / "network-runtime12-attempt1"
        if not (cls.prior / "artifact.zip").exists():
            raise unittest.SkipTest("retained authenticated network12 artifact not present")
        cls.temporary = tempfile.TemporaryDirectory(dir=HERE, prefix="public-artifact-test-")
        cls.root = Path(cls.temporary.name)
        cls.origin, _ = resume.read_origin(network)
        cls.contents = cls.root / "extracted"
        resume.extract_selected(cls.prior / "artifact.zip", cls.contents, cls.origin, network)
        cls.candidate = cls.root / "candidate"
        (cls.candidate / "build/network").mkdir(parents=True)
        shutil.copyfile(cls.prior / "contents/worker", cls.candidate / "build/network/worker")
        shutil.copyfile(cls.contents / "imported/source-snapshot.json", cls.candidate / "source-snapshot.json")
        cls.imported = copy.deepcopy(cls.origin["runtime_import"])
        cls.module = types.SimpleNamespace(**{key: getattr(network, key) for key in
                                              ("__file__", "PUBLIC_TESTS", "MEMORY", "sha", "write", "limits_ok", "validate_public_test_output")})
        # Only source-tree verification is a fixture: the real worker is hashed, never run.
        cls.module.verify_source = lambda candidate, manifest: copy.deepcopy(cls.origin["source"])

    @classmethod
    def tearDownClass(cls):
        if hasattr(cls, "temporary"):
            cls.temporary.cleanup()

    def validate(self, contents=None, imported=None, module=None):
        return resume.validate_evidence(contents or self.contents, self.candidate, imported or self.imported,
                                        self.origin, module or self.module)

    def acquire_fixture(self, out):
        out.mkdir()
        network.write(out / "import-receipt.json", self.imported)
        run = json.loads((self.prior / "run-metadata.json").read_text())
        artifact = json.loads((self.prior / "artifact-metadata.json").read_text())
        def copy_download(repository, artifact_id, destination, expected_bytes):
            self.assertEqual(repository, self.origin["repository"])
            self.assertEqual(artifact_id, self.origin["artifact_id"])
            shutil.copyfile(self.prior / "artifact.zip", destination)
        with mock.patch.object(self.module, "api", side_effect=[run, artifact], create=True) as api, \
                mock.patch.object(resume, "download_zip", side_effect=copy_download):
            receipt = resume.acquire_public_passes(self.candidate, out, self.module)
        self.assertEqual(api.call_args_list, [
            mock.call(self.origin["repository"], "/actions/runs/37390636608/attempts/1"),
            mock.call(self.origin["repository"], "/actions/artifacts/11380977548")])
        return receipt

    @staticmethod
    def hosted_environment():
        return {"GITHUB_ACTIONS": "true", "RUNNER_OS": "Linux", "GITHUB_REPOSITORY": "SmallThingz/centeral",
                "GITHUB_SHA": "1" * 40, "GITHUB_RUN_ID": "40000000000", "GITHUB_RUN_ATTEMPT": "1"}

    def test_root_import_is_offline_after_separate_acquisition(self):
        with tempfile.TemporaryDirectory(dir=self.root) as temporary, \
                mock.patch.dict(resume.os.environ, self.hosted_environment(), clear=True):
            out = Path(temporary) / "network"
            acquired = self.acquire_fixture(out)
            self.assertEqual(acquired["tests_executed"], 0)
            with mock.patch.object(self.module, "api", side_effect=AssertionError("root API forbidden"), create=True), \
                    mock.patch.object(resume, "download_zip", side_effect=AssertionError("root download forbidden")), \
                    mock.patch.object(resume.subprocess, "Popen", side_effect=AssertionError("root gh/worker forbidden")):
                records, receipt = resume.import_public_passes(self.candidate, out, self.imported, self.module)
            self.assertEqual(len(records), 2)
            self.assertEqual(receipt["tests_executed"], 0)
            self.assertEqual(receipt["acquisition_receipt_sha256"], network.sha(out / "reused-public/acquisition-receipt.json"))

    def test_rejects_acquisition_receipt_metadata_and_archive_tampering(self):
        with tempfile.TemporaryDirectory(dir=self.root) as temporary, \
                mock.patch.dict(resume.os.environ, self.hosted_environment(), clear=True):
            out = Path(temporary) / "network"
            self.acquire_fixture(out)
            root = out / "reused-public"
            for name in ("acquisition-receipt.json", "run-metadata.json"):
                with self.subTest(name=name):
                    path = root / name
                    original = path.read_bytes()
                    value = json.loads(original)
                    value["tests_executed" if name.startswith("acquisition") else "untrusted_extra"] = 1
                    path.write_text(json.dumps(value))
                    with self.assertRaisesRegex(RuntimeError, "acquisition receipt or retained metadata changed"):
                        resume.import_public_passes(self.candidate, out, self.imported, self.module)
                    self.assertFalse((root / "contents").exists())
                    path.write_bytes(original)
            with (root / "artifact.zip").open("r+b") as stream:
                stream.seek(-1, 2)
                old = stream.read(1)
                stream.seek(-1, 2)
                stream.write(bytes([old[0] ^ 1]))
            with self.assertRaisesRegex(RuntimeError, "prior ZIP identity differs"):
                resume.import_public_passes(self.candidate, out, self.imported, self.module)

    def test_authentic_selected_evidence_preserves_narrow_scope(self):
        with mock.patch.object(resume.subprocess, "Popen", side_effect=AssertionError("worker execution forbidden")):
            records = self.validate()
        self.assertEqual(len(records), 2)
        self.assertTrue(records[1]["manual_service_connected_callback"])
        self.assertFalse(records[0]["manual_service_connected_callback"])
        self.assertTrue(all(record["evidence_mode"] == "reused-authenticated-prior-pass" for record in records))
        self.assertTrue(all(not record["physical_network_proof"] and not record["lifecycle_matrix_proof"] for record in records))

    def test_rejects_current_runtime_or_full_source_drift(self):
        imported = copy.deepcopy(self.imported)
        imported["source"]["projects"]["centeralssh"]["tracked_diff_sha256"] = "0" * 64
        with self.assertRaises(RuntimeError):
            self.validate(imported=imported)
        module = copy.copy(self.module)
        module.verify_source = lambda *_: {**self.origin["source"], "verified_files": 521}
        with self.assertRaises(RuntimeError):
            self.validate(module=module)

    def test_rejects_changed_public_function_semantics(self):
        altered = self.root / "altered.py"
        altered.write_text(NETWORK.read_text().replace("def public_tests(", "def renamed_public_tests(", 1))
        module = copy.copy(self.module)
        module.__file__ = str(altered)
        with self.assertRaisesRegex(RuntimeError, "public helper"):
            self.validate(module=module)

    def test_rejects_tampered_raw_exit_identity_helpers_resources_and_host(self):
        mutations = [
            ("public-encrypted-frames.child-exit.json", lambda x: x.update(exit_code=1)),
            ("public-service-kv-tcp.child-exit.json", lambda x: x["argv"].append("--skip")),
            ("network-result.json", lambda x: x["public_tests"][0]["after"]["worker"].update(sha256="0" * 64)),
            ("network-result.json", lambda x: x["launcher_after"].update(**{"network_qualify.py": "0" * 64})),
            ("network-cgroup-result.json", lambda x: x["after"]["memory.events"].update(oom=1)),
            ("host-network-after.json", lambda x: x.update(netns="net:[0]")),
            ("network-result.json", lambda x: x["public_tests"][1].update(manual_service_connected_callback=False)),
        ]
        for name, mutate in mutations:
            with self.subTest(name=name), tempfile.TemporaryDirectory(dir=self.root) as temporary:
                destination = Path(temporary) / "evidence"
                shutil.copytree(self.contents, destination)
                path = destination / name
                value = json.loads(path.read_text())
                mutate(value)
                path.write_text(json.dumps(value))
                with self.assertRaises(RuntimeError):
                    self.validate(contents=destination)

    def test_rejects_false_completion_even_with_coherent_log_hash(self):
        with tempfile.TemporaryDirectory(dir=self.root) as temporary:
            destination = Path(temporary) / "evidence"
            shutil.copytree(self.contents, destination)
            slug = "public-service-kv-tcp"
            log = destination / (slug + ".log")
            log.write_text(log.read_text().replace(" ... ok", " ... ignored"))
            command = json.loads((destination / (slug + ".json")).read_text())
            command["log_sha256"] = network.sha(log)
            (destination / (slug + ".json")).write_text(json.dumps(command))
            result = json.loads((destination / "network-result.json").read_text())
            result["public_tests"][1]["command"] = command
            (destination / "network-result.json").write_text(json.dumps(result))
            with self.assertRaisesRegex(RuntimeError, "one-test successful completion"):
                self.validate(contents=destination)


if __name__ == "__main__":
    unittest.main()
