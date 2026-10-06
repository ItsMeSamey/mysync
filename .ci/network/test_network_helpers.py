#!/usr/bin/env python3
"""Synthetic policy regressions only; never launch apps or namespaces."""
import copy
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch, MagicMock
import zipfile

import network_qualify as network
import network_cgroup as group
import mapped_namespace as mapped
import namespace_preflight as preflight

HERE = Path(__file__).resolve().parent

class NetworkPolicyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix=".tmp-network-unit-", dir=HERE)
        self.root = Path(self.temp.name)

    def tearDown(self):
        self.temp.cleanup()

    def archive(self, members):
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w:gz") as tar:
            for name, data, kind in members:
                member = tarfile.TarInfo(name)
                if kind == "link":
                    member.type = tarfile.SYMTYPE
                    member.linkname = "outside"
                    tar.addfile(member)
                else:
                    member.size = len(data)
                    tar.addfile(member, io.BytesIO(data))
        target = self.root / "artifact.zip"
        with zipfile.ZipFile(target, "w") as zipped:
            zipped.writestr("qualification-linux.tar.gz", stream.getvalue())
        return target, "sha256:" + network.sha(target)

    def test_original_zip_digest_and_selected_regular_members(self):
        archive, digest = self.archive([
            ("source-snapshot.json", b"{}", "file"),
            (network.WORKER, b"worker", "file"),
            ("build/evidence/linux/artifacts/desktop", b"not needed", "file"),
        ])
        network.extract_archive(archive, digest, self.root / "imported")
        self.assertEqual((self.root / "imported" / network.WORKER).read_bytes(), b"worker")
        self.assertFalse((self.root / "imported/build/evidence/linux/artifacts/desktop").exists())
        with self.assertRaisesRegex(RuntimeError, "digest"):
            network.extract_archive(archive, "sha256:" + "0" * 64, self.root / "bad")

    def test_archive_rejects_traversal_links_and_case_collisions(self):
        cases = [
            [("../escape", b"x", "file")],
            [("/escape", b"x", "file")],
            [(network.WORKER, b"", "link")],
            [(network.WORKER, b"a", "file"), (network.WORKER.upper(), b"b", "file")],
        ]
        for index, members in enumerate(cases):
            archive, digest = self.archive(members)
            with self.subTest(index=index), self.assertRaises(RuntimeError):
                network.extract_archive(archive, digest, self.root / ("bad-" + str(index)))

    def valid_receipts(self):
        limits = {"memory.max": network.MEMORY, "memory.swap.max": 0, "pids.max": 512, "cpu.max": [200000, 100000]}
        build = {"schema": "centeral-hosted-build-v1", "platform": "linux", "status": "success", "build_exit_code": 0,
                 "source_before": {"manifest_sha256": "manifest"}, "source_after": {"manifest_sha256": "manifest"},
                 "origin": {"kind": "github-actions", "repository": "owner/repo", "snapshot_commit": "a" * 40,
                            "run_id": "42", "run_attempt": "1"},
                 "artifacts": [{"path": network.WORKER, "kind": "namespace-worker-executable", "project": "centeral",
                                "sha256": "b" * 64, "bytes": 123}]}
        cgroup = {"status": "success", "systemd_run_exit_code": 0,
                  "inner": {"status": "success", "command_exit_code": 0, "resource_failures": {},
                            "limits": limits, "limits_after": copy.deepcopy(limits)}}
        return build, cgroup

    def test_receipts_pin_origin_source_and_hard_limits(self):
        build, cgroup = self.valid_receipts()
        self.assertEqual(network.validate_receipts(build, cgroup, "manifest", "owner/repo", "a" * 40, 42, 1)["path"], network.WORKER)
        for field in ("repository", "snapshot_commit", "run_id", "run_attempt"):
            altered = copy.deepcopy(build)
            altered["origin"][field] = "wrong"
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                network.validate_receipts(altered, cgroup, "manifest", "owner/repo", "a" * 40, 42, 1)
        altered = copy.deepcopy(build)
        altered["source_after"] = {"manifest_sha256": "different"}
        with self.assertRaises(RuntimeError):
            network.validate_receipts(altered, cgroup, "manifest", "owner/repo", "a" * 40, 42, 1)
        for field, value in [("memory.max", "max"), ("pids.max", 513), ("cpu.max", [300000, 100000])]:
            altered = copy.deepcopy(cgroup)
            altered["inner"]["limits"][field] = value
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                network.validate_receipts(build, altered, "manifest", "owner/repo", "a" * 40, 42, 1)
        altered = copy.deepcopy(cgroup)
        altered["inner"]["resource_failures"] = {"memory.events.oom_kill": 1}
        with self.assertRaises(RuntimeError):
            network.validate_receipts(build, altered, "manifest", "owner/repo", "a" * 40, 42, 1)

    def test_kernel_limits_reject_missing_malformed_and_unbounded(self):
        values = {"memory.max": str(network.MEMORY), "memory.swap.max": "0", "pids.max": "512", "cpu.max": "200000 100000"}
        for name, value in values.items():
            (self.root / name).write_text(value)
        self.assertTrue(network.limits_ok(group.read_limits(self.root)))
        for value in ("max", "", "not-a-limit", "300000 100000", "200000 0"):
            (self.root / "cpu.max").write_text(value)
            with self.subTest(value=value), self.assertRaises(RuntimeError):
                group.read_limits(self.root)
        (self.root / "cpu.max").write_text(values["cpu.max"])
        (self.root / "memory.max").unlink()
        with self.assertRaises(FileNotFoundError):
            group.read_limits(self.root)

    def matrix(self, cases):
        path = self.root / "results.json"
        path.write_text(json.dumps([{"case": case, "passed": True} for case in cases]))
        for name in ("a", "b", "bootstrap1", "bootstrap2", "bootstrap3", "bootstrap4"):
            (self.root / (name + ".log")).write_text('QA {"complete":true}\ntest result: ok. 1 passed;\n')
        return path

    def test_resource_events_reject_oom_and_task_exhaustion(self):
        before = {"memory.events": {"oom": 0, "oom_kill": 0}, "pids.events": {"max": 0}}
        self.assertEqual(group.bad_events(before, copy.deepcopy(before)), {})
        after = {"memory.events": {"oom": 1, "oom_kill": 1}, "pids.events": {"max": 2}}
        self.assertEqual(group.bad_events(before, after), {
            "memory.events.oom": 1, "memory.events.oom_kill": 1, "pids.events.max": 2,
        })

    def test_matrix_requires_every_case_and_peer_completion(self):
        path = self.matrix(sorted(network.CASES))
        self.assertEqual(network.validate_matrix(path, "cone")["completed_worker_logs"], 6)
        (self.root / "bootstrap4.log").unlink()
        with self.assertRaisesRegex(RuntimeError, "missing"):
            network.validate_matrix(path, "cone")
        path = self.matrix(sorted(network.CASES))
        (self.root / "a.log").write_text('QA {"ready":true}\n')
        with self.assertRaisesRegex(RuntimeError, "completion"):
            network.validate_matrix(path, "cone")
        path = self.matrix(sorted(network.CASES)[:-1])
        with self.assertRaisesRegex(RuntimeError, "incomplete"):
            network.validate_matrix(path, "cone")
        path = self.matrix(["cross-network-account-connection", "relay-to-direct-upgrade"])
        self.assertEqual(len(network.validate_matrix(path, "relay", upgrade=True)["cases"]), 2)
        with self.assertRaises(RuntimeError):
            network.validate_matrix(path, "relay")

    def test_timeout_is_fatal_and_preserves_real_child_exit(self):
        process = MagicMock()
        process.wait.side_effect = [subprocess.TimeoutExpired(["owned-child"], 1), -9]
        with patch.object(network.subprocess, "Popen", return_value=process), self.assertRaises(network.LaunchTimeout):
            network.logged(self.root, "timeout", ["owned-child"], self.root, timeout=1)
        process.kill.assert_called_once()
        record = json.loads((self.root / "timeout.json").read_text())
        self.assertEqual(record["exit_code"], -9)
        self.assertTrue(record["timeout"])
        self.assertEqual(record["status"], "failed")

    def timed_out_process(self):
        process = MagicMock()
        process.wait.side_effect = [subprocess.TimeoutExpired(["owned-child"], 1), -9]
        return process

    def test_timeout_remains_fatal_when_log_hash_fails(self):
        process = self.timed_out_process()
        raw_seen_before_hash = []
        def broken_hash(path):
            raw_seen_before_hash.append((self.root / "hash-failure.child-exit.json").is_file())
            raise OSError("hash failure")
        with patch.object(network.subprocess, "Popen", return_value=process), patch.object(network, "sha", side_effect=broken_hash):
            with self.assertRaises(network.LaunchTimeout):
                network.logged(self.root, "hash-failure", ["owned-child"], self.root, timeout=1)
        raw = json.loads((self.root / "hash-failure.child-exit.json").read_text())
        self.assertEqual(raw["exit_code"], -9)
        self.assertTrue(raw["timeout"])
        self.assertEqual(raw_seen_before_hash, [True])

    def test_timeout_remains_fatal_when_receipt_writes_fail(self):
        for name, fail_raw in [("raw-failure", True), ("final-failure", False)]:
            process = self.timed_out_process()
            real_write = network.write
            def broken_write(path, record):
                if fail_raw or not str(path).endswith(".child-exit.json"):
                    raise OSError("receipt failure")
                real_write(path, record)
            with patch.object(network.subprocess, "Popen", return_value=process), patch.object(network, "write", side_effect=broken_write):
                with self.subTest(name=name), self.assertRaises(network.LaunchTimeout):
                    network.logged(self.root, name, ["owned-child"], self.root, timeout=1)
            if not fail_raw:
                self.assertEqual(json.loads((self.root / (name + ".child-exit.json")).read_text())["exit_code"], -9)

    def test_failed_cleanup_remains_fatal_with_unknown_child_exit(self):
        process = MagicMock()
        process.wait.side_effect = subprocess.TimeoutExpired(["owned-child"], 1)
        process.kill.side_effect = PermissionError("cleanup failed")
        process.returncode = None
        with patch.object(network.subprocess, "Popen", return_value=process), self.assertRaises(network.FatalLaunchError):
            network.logged(self.root, "cleanup-failure", ["owned-child"], self.root, timeout=1)
        raw = json.loads((self.root / "cleanup-failure.child-exit.json").read_text())
        self.assertIsNone(raw["exit_code"])
        self.assertIn("cleanup_error", raw)

    def test_namespace_flags_are_private_and_forked(self):
        command = mapped.PRIVATE_FLAGS
        for flag in ("--mount", "--net", "--pid", "--fork", "--mount-proc", "--kill-child"):
            self.assertIn(flag, command)
        self.assertEqual(command[command.index("--propagation") + 1], "private")

    def test_mapping_uses_only_observed_single_ids_and_rejects_broadening(self):
        ancestry = [{"uid": 0, "gid": 0}, {"uid": 1001, "gid": 1001}, {"uid": 0, "gid": 121}]
        actual = mapped.derive_maps(1001, 1001, ancestry)
        self.assertEqual(actual, {"uid": [[0, 0, 1], [1001, 1001, 1]], "gid": [[0, 0, 1], [121, 121, 1], [1001, 1001, 1]]})
        self.assertEqual(mapped.map_rows("0 0 1\n1001 1001 1\n"), actual["uid"])
        for bad in (ancestry + [{"uid": 2000, "gid": 1001}], ancestry + [{"uid": 0, "gid": value} for value in (122, 123, 124)]):
            with self.assertRaises(RuntimeError):
                mapped.derive_maps(1001, 1001, bad)
        with self.assertRaises(RuntimeError):
            mapped.derive_maps(0, 0, ancestry)
        with self.assertRaises(RuntimeError):
            mapped.map_rows("0 0 65536\n")

    def test_private_readback_requires_all_namespaces_exact_maps_and_access(self):
        maps = {"uid": [[0, 0, 1], [1001, 1001, 1]], "gid": [[0, 0, 1], [1001, 1001, 1]]}
        host = {"namespaces": {name: name + ":host" for name in ("user", "mnt", "net", "pid")}}
        observation = {"identity": {"pid": 1, "uid": 0, "gid": 0, "status": {"NoNewPrivs": "1", "Uid": "0 0 0 0", "Gid": "0 0 0 0", "Groups": ""},
                        "uid_map": "0 0 1\n1001 1001 1\n", "gid_map": "0 0 1\n1001 1001 1\n",
                        "namespaces": {name: name + ":private" for name in host["namespaces"]}},
                       "access": [{"ok": True}]}
        mapped.validate_private(observation, host, maps)
        for name in host["namespaces"]:
            broken = copy.deepcopy(observation)
            broken["identity"]["namespaces"][name] = host["namespaces"][name]
            with self.subTest(name=name), self.assertRaises(RuntimeError):
                mapped.validate_private(broken, host, maps)
        for change in ("map", "no-new-privileges", "access", "pid", "fsuid", "groups"):
            broken = copy.deepcopy(observation)
            if change == "map": broken["identity"]["gid_map"] = "0 0 1\n"
            elif change == "no-new-privileges": broken["identity"]["status"]["NoNewPrivs"] = "0"
            elif change == "access": broken["access"][0]["ok"] = False
            elif change == "fsuid": broken["identity"]["status"]["Uid"] = "0 0 0 65534"
            elif change == "groups": broken["identity"]["status"]["Groups"] = "123"
            else: broken["identity"]["pid"] = 25
            with self.subTest(change=change), self.assertRaises(RuntimeError):
                mapped.validate_private(broken, host, maps)

    def test_namespace_failure_is_fatal_when_admission_or_cleanup_is_uncertain(self):
        raw = self.root / "private.child-exit.json"
        receipt = self.root / "access.json"
        raw.write_text(json.dumps({"exit_code": 125}))
        receipt.write_text(json.dumps({"exit_code": 125, "observed_child_exit_code": -9}))
        with patch.object(network, "logged", side_effect=RuntimeError("launch failed")):
            with self.assertRaises(network.FatalLaunchError):
                network.mapped_logged(self.root, "private", ["owned"], self.root, {}, receipt)
        raw.write_text(json.dumps({"exit_code": 1}))
        receipt.write_text(json.dumps({"exit_code": 1, "observed_child_exit_code": 1, "execution_admitted": True}))
        with patch.object(network, "logged", side_effect=RuntimeError("real test failed")):
            with self.assertRaisesRegex(RuntimeError, "real test failed") as error:
                network.mapped_logged(self.root, "private", ["owned"], self.root, {}, receipt)
            self.assertNotIsInstance(error.exception, network.FatalLaunchError)

    def test_failed_pidfd_acquisition_reaps_only_the_gated_owned_child(self):
        process = MagicMock()
        process.poll.return_value = None
        process.wait.return_value = 125
        record = {}
        self.assertTrue(mapped.stop_owned_child(process, None, record))
        self.assertEqual(record["cleanup_child_exit_code"], 125)
        process.kill.assert_not_called()
        process.wait.side_effect = [subprocess.TimeoutExpired(["owned-pre-map-child"], 5), -9]
        record = {}
        self.assertTrue(mapped.stop_owned_child(process, None, record))
        process.kill.assert_called_once()
        self.assertEqual(record["cleanup_child_exit_code"], -9)
        record = {"execution_admitted": True}
        self.assertFalse(mapped.stop_owned_child(process, None, record))
        self.assertIn("missing pidfd", record["cleanup_error"])

    def forwarding_snapshot(self, namespace, value):
        return {view: {"namespace": namespace, "value": value} for view in ("proc", "private_proc")}

    def test_forwarding_accepts_both_initial_baselines_with_isolated_opposite_and_enable(self):
        for baseline in (0, 1):
            for requested in (1 - baseline, 1):
                observations = {"outer": self.forwarding_snapshot("net:[10]", baseline),
                                "router": self.forwarding_snapshot("net:[11]", requested)}
                with self.subTest(baseline=baseline, requested=requested):
                    preflight.validate_forwarding_pair(observations, "net:[10]", "net:[11]", baseline, requested)

    def test_forwarding_rejects_outer_change_including_initial_one(self):
        for baseline in (0, 1):
            observations = {"outer": self.forwarding_snapshot("net:[10]", 1 - baseline),
                            "router": self.forwarding_snapshot("net:[11]", 1 - baseline)}
            with self.subTest(baseline=baseline), self.assertRaisesRegex(RuntimeError, "outer private forwarding changed"):
                preflight.validate_forwarding_pair(observations, "net:[10]", "net:[11]", baseline, 1 - baseline)

    def test_forwarding_rejects_wrong_namespace_view_disagreement_and_no_transition(self):
        valid = {"outer": self.forwarding_snapshot("net:[10]", 1), "router": self.forwarding_snapshot("net:[11]", 0)}
        for change in ("router_namespace", "outer_namespace", "proc_disagreement", "no_transition", "malformed_value"):
            observations = copy.deepcopy(valid)
            if change == "router_namespace": observations["router"] = self.forwarding_snapshot("net:[10]", 0)
            elif change == "outer_namespace": observations["outer"] = self.forwarding_snapshot("net:[11]", 1)
            elif change == "proc_disagreement": observations["router"]["private_proc"]["value"] = 1
            elif change == "no_transition": observations["router"] = self.forwarding_snapshot("net:[11]", 1)
            else: observations["router"]["proc"]["value"] = True
            with self.subTest(change=change), self.assertRaises(RuntimeError):
                preflight.validate_forwarding_pair(observations, "net:[10]", "net:[11]", 1, 0)
        with self.assertRaisesRegex(RuntimeError, "distinct"):
            preflight.validate_forwarding_pair(valid, "net:[10]", "net:[10]", 1, 0)

    def test_forwarding_orchestration_reads_before_writes_and_stops_on_real_outer_change(self):
        for baseline in (0, 1):
            initial = [self.forwarding_snapshot("net:[10]", baseline), self.forwarding_snapshot("net:[11]", baseline)]
            opposite = [self.forwarding_snapshot("net:[10]", baseline), self.forwarding_snapshot("net:[11]", 1 - baseline)]
            enabled = [self.forwarding_snapshot("net:[10]", baseline), self.forwarding_snapshot("net:[11]", 1)]
            events = []
            observations = iter(initial + opposite + enabled)
            def read(*args):
                events.append("read")
                return next(observations)
            def write(*args): events.append(("write", args[-2]))
            record = {}
            with patch.object(preflight, "read_forwarding", side_effect=read), patch.object(preflight, "run", side_effect=write):
                preflight.qualify_forwarding(self.root, ("nsenter", "owned"), "net:[10]", "net:[11]", record)
            self.assertEqual(events, ["read", "read", ("write", str(1 - baseline)), "read", "read", ("write", "1"), "read", "read"])
            self.assertEqual(record["forwarding_check"]["status"], "success")
            leak = [self.forwarding_snapshot("net:[10]", 1 - baseline), self.forwarding_snapshot("net:[11]", 1 - baseline)]
            with patch.object(preflight, "read_forwarding", side_effect=initial + leak), patch.object(preflight, "run") as write:
                with self.assertRaisesRegex(RuntimeError, "outer private forwarding changed"):
                    preflight.qualify_forwarding(self.root, ("nsenter", "owned"), "net:[10]", "net:[11]", {})
                self.assertEqual(write.call_count, 1)

    def test_sealed_launcher_inputs_reject_edits_and_wrong_types(self):
        inputs = {"schema": "centeral-network-launcher-input-v1", "runtime_run_id": "42",
                  "runtime_commit": "a" * 40, "include_relay": True}
        path = self.root / "launcher-input.json"
        path.write_text(json.dumps(inputs))
        (self.root / "launcher-input.sha256").write_text(network.sha(path) + "\n")
        self.assertEqual(network.read_inputs(self.root)[0], inputs)
        changed = {**inputs, "runtime_commit": "b" * 40}
        path.write_text(json.dumps(changed))
        with self.assertRaisesRegex(RuntimeError, "seal"):
            network.read_inputs(self.root)
        for field, value in [("runtime_commit", "a" * 39), ("runtime_run_id", "42\nextra=bad"),
                             ("include_relay", "true"), ("include_relay", 1)]:
            with self.subTest(field=field, value=value), self.assertRaises(RuntimeError):
                network.validate_inputs({**inputs, field: value})

    def test_address_lifetimes_are_normalized_without_hiding_config(self):
        original = [{"ifname": "eth0", "flags": ["UP"], "addr_info": [{"local": "192.0.2.1", "prefixlen": 24,
                     "valid_life_time": 120, "preferred_life_time": 100, "scope": "global"}]}]
        elapsed = copy.deepcopy(original)
        elapsed[0]["addr_info"][0].update(valid_life_time=119, preferred_life_time=99)
        self.assertEqual(group.normalize_addresses(original), group.normalize_addresses(elapsed))
        self.assertEqual(original[0]["addr_info"][0]["valid_life_time"], 120)
        changed = copy.deepcopy(elapsed)
        changed[0]["addr_info"][0]["prefixlen"] = 25
        self.assertNotEqual(group.normalize_addresses(original), group.normalize_addresses(changed))
        changed[0]["addr_info"][0]["local"] = "192.0.2.2"
        self.assertNotEqual(group.normalize_addresses(original), group.normalize_addresses(changed))

    def test_malformed_inner_results_always_preserve_failed_outer_receipt(self):
        result = self.root / "inner.json"
        target = self.root / "outer.json"
        malformed = ["{", "null", "[]", json.dumps({"status": "success", "unit": "owned.service", "limits": []})]
        for index, text in enumerate(malformed):
            result.write_text(text)
            record = {"unit": "owned.service", "systemd_run_exit_code": 0}
            with self.subTest(index=index):
                self.assertEqual(group.finalize_outer(record, result, target), 125)
                saved = json.loads(target.read_text())
                self.assertEqual(saved["status"], "failed")
                self.assertIn("finished_unix", saved)

    def test_worker_inventory_requires_exact_unique_test_names(self):
        names = ["net::qualification_worker::namespace_peer"] + [item[1] for item in network.PUBLIC_TESTS]
        valid = "\n".join(name + ": test" for name in names)
        self.assertEqual(network.validate_worker_listing(valid), names)
        for invalid in (valid.replace(names[1], "prefix_" + names[1]),
                        valid + "\n" + names[1] + ": test", valid.replace(names[2] + ": test", "")):
            with self.subTest(invalid=invalid), self.assertRaises(RuntimeError):
                network.validate_worker_listing(invalid)

    def public_output(self, name):
        return ("running 1 test\ntest " + name + " ... ok\n\n"
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 238 filtered out; finished in 1.25s\n")

    def test_public_completion_rejects_zero_ignored_wrong_or_multiple_tests(self):
        name = network.PUBLIC_TESTS[0][1]
        valid = self.public_output(name)
        self.assertEqual(network.validate_public_test_output(valid, name)["passed"], 1)
        malformed = ["", valid.replace("running 1 test", "running 0 tests"),
                     valid.replace("1 passed", "0 passed"), valid.replace("0 ignored", "1 ignored"),
                     valid.replace("0 failed", "1 failed"), valid.replace(name, "wrong::test"), valid + valid]
        for text in malformed:
            with self.subTest(text=text), self.assertRaises(RuntimeError):
                network.validate_public_test_output(text, name)

    def public_fixture(self):
        worker = self.root / "worker"
        worker.write_bytes(b"inert-worker-fixture")
        source = {"manifest_sha256": "manifest", "verified_files": 522}
        identity = {"sha256": network.sha(worker), "bytes": worker.stat().st_size}
        host = {"netns": "net:[fixture]", "mountns": "mnt:[fixture]"}
        return worker, source, identity, host

    def test_public_identity_rejects_changed_source_worker_and_namespace(self):
        worker, source, identity, host = self.public_fixture()
        links = lambda path: host["netns" if path.endswith("/net") else "mountns"]
        with patch.object(network, "verify_source", return_value=source), patch.object(network.os, "readlink", side_effect=links):
            before = network.public_identity(self.root, worker, source, identity, host)
            self.assertEqual(before["worker"], identity)
            with self.assertRaises(network.FatalLaunchError):
                network.public_identity(self.root, worker, {**source, "verified_files": 523}, identity, host)
            worker.write_bytes(b"changed")
            with self.assertRaises(network.FatalLaunchError):
                network.public_identity(self.root, worker, source, identity, host)
        worker, source, identity, host = self.public_fixture()
        with patch.object(network, "verify_source", return_value=source), patch.object(network.os, "readlink", return_value="foreign"):
            with self.assertRaises(network.FatalLaunchError):
                network.public_identity(self.root, worker, source, identity, host)

    def test_public_commands_are_exact_sequential_bounded_and_isolated(self):
        worker, source, identity, host = self.public_fixture()
        calls = []
        observed = {"source": source, "worker": identity, "namespaces": host}
        def fake_logged(out, slug, argv, cwd, env, timeout):
            calls.append((slug, argv, cwd, env, timeout))
            (out / (slug + ".log")).write_text(self.public_output(argv[-1]))
            return {"exit_code": 0, "status": "success"}
        record = {}
        with patch.object(network, "public_identity", return_value=observed) as guard, patch.object(network, "logged", side_effect=fake_logged):
            network.public_tests(self.root, self.root, worker, {"marker": "preserved"}, source, identity, host, record)
        self.assertEqual(guard.call_count, 4)
        self.assertEqual([call[4] for call in calls], [120, 240])
        for call, expected in zip(calls, network.PUBLIC_TESTS):
            self.assertEqual(call[1], [str(worker), "--exact", "--ignored", "--test-threads=1", "--format=pretty", "--color=never", expected[1]])
            self.assertEqual(call[3]["marker"], "preserved")
            self.assertEqual(list(Path(call[3]["TMPDIR"]).iterdir()), [])
        self.assertNotEqual(calls[0][3]["TMPDIR"], calls[1][3]["TMPDIR"])
        self.assertEqual([entry["status"] for entry in record["public_tests"]], ["success", "success"])
        self.assertTrue(record["public_tests"][1]["manual_service_connected_callback"])
        self.assertTrue(all(entry["before"] == entry["after"] for entry in record["public_tests"]))

    def test_public_timeout_stops_next_test_and_preserves_failure_guard(self):
        worker, source, identity, host = self.public_fixture()
        observed = {"source": source, "worker": identity, "namespaces": host}
        record = {}
        with patch.object(network, "public_identity", return_value=observed) as guard, patch.object(network, "logged", side_effect=network.LaunchTimeout("owned timeout")) as launch:
            with self.assertRaises(network.LaunchTimeout):
                network.public_tests(self.root, self.root, worker, {}, source, identity, host, record)
        self.assertEqual(launch.call_count, 1)
        self.assertEqual(guard.call_count, 2)
        saved = json.loads((self.root / "network-result.json").read_text())["public_tests"]
        self.assertEqual(len(saved), 1)
        self.assertEqual(saved[0]["status"], "failed")
        self.assertEqual(saved[0]["before"], saved[0]["after"])

    def test_public_identity_change_after_success_prevents_later_launch(self):
        worker, source, identity, host = self.public_fixture()
        observed = {"source": source, "worker": identity, "namespaces": host}
        def fake_logged(out, slug, argv, cwd, env, timeout):
            (out / (slug + ".log")).write_text(self.public_output(argv[-1]))
            return {"exit_code": 0, "status": "success"}
        record = {}
        with patch.object(network, "public_identity", side_effect=[observed, network.FatalLaunchError("worker changed")]), patch.object(network, "logged", side_effect=fake_logged) as launch:
            with self.assertRaises(network.FatalLaunchError):
                network.public_tests(self.root, self.root, worker, {}, source, identity, host, record)
        self.assertEqual(launch.call_count, 1)
        self.assertEqual(record["public_tests"][0]["status"], "failed")
        self.assertIn("identity_error", record["public_tests"][0])

if __name__ == "__main__":
    unittest.main()
