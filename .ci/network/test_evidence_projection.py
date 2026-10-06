import copy
import hashlib
import json
import unittest
from unittest.mock import patch

import evidence_projection as p

PUBLIC = "ab" * 32
SEED = "cd" * 32
TOKEN = "ef" * 32


def encoded(value):
    return json.dumps(value, separators=(",", ":")).encode()


def qa(value):
    return b"QA " + encoded(value) + b"\n"


def status():
    return {
        "peers": [PUBLIC],
        "connections": [{"key": PUBLIC, "generation": 1, "closing": False, "queued": 0}],
        "routes": [{"key": PUBLIC, "connected": True, "remote": "198.18.0.250:49738"}],
        "tracked": 1,
        "peer_details": [{"key": PUBLIC, "attempts": 2, "priority": "High", "queued": False,
                          "connecting": False, "client": True, "proven": True, "explicit": True,
                          "waiting": False, "force_relaying": False}],
        "forced": 0, "tasks": 32, "fds": 40,
    }


class ProjectionTests(unittest.TestCase):
    def unpack(self, function, raw):
        output, metadata = function(raw)
        value = json.loads(output)
        self.assertEqual(metadata["source_sha256"], hashlib.sha256(raw).hexdigest())
        self.assertEqual(metadata["source_bytes"], len(raw))
        self.assertEqual(metadata["projected_sha256"], hashlib.sha256(output).hexdigest())
        self.assertEqual(metadata["projected_bytes"], len(output))
        self.assertFalse(metadata["qualification_success_inferred"])
        self.assertNotIn("status", metadata)
        self.assertEqual(value["metadata"], {k: v for k, v in metadata.items()
                                           if k not in ("projected_sha256", "projected_bytes")})
        return output, metadata, value

    def test_worker_ready_prefixed_by_libtest_and_complete(self):
        ready = {"ready": True, "key": PUBLIC, "tcp_port": 1, "udp_port": 2, "dht_port": 3}
        raw = ("test " + p.TEST + " ... ").encode() + qa(ready)
        raw += qa({"complete": True})
        raw += b"test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 162 filtered out; finished in 6.85s\n"
        _, meta, value = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["completion_markers"],
                         {"qa_complete": 1, "rust_one_test_passed": 1, "rust_one_test_failed": 0})
        self.assertEqual([r["kind"] for r in value["records"]],
                         ["qa_ready", "qa_complete", "rust_one_test_result"])

    def test_source_status_fields_and_public_keys_survive(self):
        raw = qa({"ok": status()})
        output, meta, value = self.unpack(p.project_private_worker, raw)
        self.assertIn(PUBLIC.encode(), output)
        self.assertEqual(value["records"][0]["value"], status())
        self.assertEqual(meta["omitted_lines"], 0)

    def test_status_accepts_numeric_addresses_only(self):
        fixture = status()
        fixture["routes"][0]["remote"] = "[2001:db8::1]:1234"
        self.assertEqual(self.unpack(p.project_private_worker, qa({"ok": fixture}))[1]["retained_records"], 1)
        for remote in ("secret-token.invalid:1234", "[fe80::1%credential]:123", "127.0.0.1:65536"):
            fixture["routes"][0]["remote"] = remote
            output, meta, _ = self.unpack(p.project_private_worker, qa({"ok": fixture}))
            self.assertEqual(meta["retained_records"], 0)
            self.assertNotIn(remote.encode(), output)

    def test_seeds_tokens_generic_sdk_trace_and_errors_are_omitted(self):
        raw = ("TRACE private seed=" + SEED + " token=" + TOKEN + "\n").encode()
        raw += qa({"ok": {"type": "device_invite", "data": {"seed": SEED, "token": TOKEN}}})
        raw += qa({"error": TOKEN})
        raw += ("panic: " + SEED + "\n").encode()
        output, meta, _ = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["retained_records"], 0)
        self.assertEqual(meta["omitted_lines"], 4)
        self.assertNotIn(SEED.encode(), output)
        self.assertNotIn(TOKEN.encode(), output)

    def test_unknown_status_field_rejects_whole_object(self):
        fixture = status()
        fixture["token"] = TOKEN
        output, meta, _ = self.unpack(p.project_private_worker, qa({"ok": fixture}))
        self.assertEqual(meta["retained_records"], 0)
        self.assertNotIn(TOKEN.encode(), output)

    def test_bool_cannot_masquerade_as_port_and_schema_cannot_masquerade_as_status(self):
        raw = qa({"ready": True, "key": PUBLIC, "tcp_port": True, "udp_port": 2, "dht_port": 3})
        fixture = status()
        fixture["peer_details"][0]["queued"] = 1
        raw += qa({"ok": fixture})
        self.assertEqual(self.unpack(p.project_private_worker, raw)[1]["retained_records"], 0)

    def test_duplicate_keys_malformed_json_and_trailing_text_rejected(self):
        raw = b'QA {"complete":false,"complete":true}\nQA {"complete":true} trailing\nQA {\n'
        _, meta, _ = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["omitted_by_reason"], {"malformed_known": 3})
        self.assertEqual(meta["completion_markers"]["qa_complete"], 0)

    def test_missing_rust_completion_and_failure_do_not_become_pass(self):
        raw = qa({"complete": True}) + b"FAILED\n"
        raw += b"test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 162 filtered out; finished in 0.03s\n"
        _, meta, _ = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["completion_markers"]["rust_one_test_passed"], 0)
        self.assertEqual(meta["completion_markers"]["rust_one_test_failed"], 1)
        _, partial, _ = self.unpack(p.project_private_worker, b'QA {"complete":')
        self.assertEqual(partial["retained_records"], 0)
        self.assertEqual(partial["completion_markers"]["qa_complete"], 0)

    def test_zero_or_two_test_summary_not_accepted_as_one_test(self):
        raw = b"test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 162 filtered out; finished in 0.00s\n"
        raw += b"test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 161 filtered out; finished in 0.01s\n"
        self.assertEqual(self.unpack(p.project_private_worker, raw)[1]["retained_records"], 0)

    def test_line_hashes_preserve_original_line_endings_and_invalid_utf8_is_counted(self):
        raw = b"QUIET\r\n\xff\nHOLD"
        _, meta, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual(meta["source_lines"], 3)
        self.assertEqual(meta["omitted_by_reason"], {"invalid_utf8": 1})
        self.assertEqual(value["records"][0]["source_line_sha256"], hashlib.sha256(b"QUIET\r\n").hexdigest())
        self.assertEqual(value["records"][1]["source_line"], 3)
        self.assertEqual(value["records"][1]["source_line_sha256"], hashlib.sha256(b"HOLD").hexdigest())

    def test_guard_markers_and_busy_command_credentials(self):
        command = "/opt/" + SEED + "/node --token " + TOKEN
        busy = ("BUSY pid=123 cpu=47.2% core cmd=" + command + "\n").encode()
        raw = b"HOLD\nQUIET\nCONTAMINATED\n" + busy
        output, _, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual([r.get("marker") for r in value["records"][:3]], ["HOLD", "QUIET", "CONTAMINATED"])
        record = value["records"][3]
        self.assertEqual(record["pid"], 123)
        self.assertEqual(record["cpu"], "47.2% core")
        self.assertEqual(record["executable"], "node")
        self.assertEqual(record["logged_command_sha256"], hashlib.sha256(command.encode()).hexdigest())
        self.assertEqual(record["source_line_sha256"], hashlib.sha256(busy).hexdigest())
        self.assertNotIn(SEED.encode(), output)
        self.assertNotIn(TOKEN.encode(), output)
        self.assertNotIn(command.encode(), output)

    def test_unknown_executable_is_not_echoed(self):
        command = "/opt/" + TOKEN + " --credential " + SEED
        raw = ("BUSY pid=1 cpu=new-running cmd=" + command + "\n").encode()
        output, _, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual(value["records"][0]["executable"], "unrecognized")
        self.assertNotIn(TOKEN.encode(), output)
        self.assertNotIn(SEED.encode(), output)

    def test_busy_bounds_and_malformed_markers_do_not_leak(self):
        raw = b"BUSY pid=0 cpu=1.0% core cmd=node\nBUSY pid=12 cpu=NaN cmd=secret\n"
        raw += ("BUSY pid=12 cpu=1.0% core cmd=" + "x" * 241 + "\n").encode()
        raw += b"CONTAMINATED credential\n"
        self.assertEqual(self.unpack(p.project_matrix_guard, raw)[1]["retained_records"], 0)

    def test_case_failure_and_matrix_rows_omit_error_text(self):
        rows = [{"case": "cross-network-account-connection", "passed": True},
                {"case": "file-replication-integrity", "passed": False, "error": TOKEN}]
        raw = b"PASS cross-network-account-connection\n"
        raw += ("FAIL file-replication-integrity " + TOKEN + "\n").encode()
        raw += b"MATRIX_COMPLETE routed " + encoded(rows) + b"\n"
        output, _, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual(value["records"][1]["marker"], "FAIL")
        final = value["records"][2]["rows"]
        self.assertEqual(final[1]["error_sha256"], hashlib.sha256(TOKEN.encode()).hexdigest())
        self.assertFalse(final[1]["passed"])
        self.assertNotIn(TOKEN.encode(), output)

    def test_unknown_case_and_bad_complete_marker_not_promoted(self):
        raw = b"PASS arbitrary\nMATRIX_COMPLETE routed [{\"case\":[],\"passed\":true}]\n"
        self.assertEqual(self.unpack(p.project_matrix_guard, raw)[1]["retained_records"], 0)

    def test_results_keep_failure_exit_and_error_hash_omit_bad_rows(self):
        rows = [{"case": "cross-network-account-connection", "passed": True},
                {"case": "infrastructure", "passed": False, "error": TOKEN},
                {"case": "worker-completion-b", "passed": False, "exit_code": -15},
                {"case": "file-replication-integrity", "passed": True, "secret": SEED},
                {"case": [], "passed": True},
                {"case": "unknown", "passed": True},
                {"case": "tcp-tunnel-2MiB", "passed": 1}]
        output, meta, value = self.unpack(p.project_matrix_results, encoded(rows))
        self.assertEqual(meta["source_rows"], 7)
        self.assertEqual(meta["retained_rows"], 3)
        self.assertEqual(meta["omitted_rows"], 4)
        self.assertEqual([r["source_row"] for r in value["rows"]], [1, 2, 3])
        self.assertEqual(value["rows"][2]["exit_code"], -15)
        self.assertEqual(value["rows"][1]["error_sha256"], hashlib.sha256(TOKEN.encode()).hexdigest())
        self.assertNotIn(TOKEN.encode(), output)
        self.assertNotIn(SEED.encode(), output)

    def test_results_empty_and_duplicate_rows_are_observations_not_success(self):
        for rows in ([], [{"case": "tcp-tunnel-2MiB", "passed": True}] * 2):
            _, meta, _ = self.unpack(p.project_matrix_results, encoded(rows))
            self.assertEqual(meta["source_rows"], len(rows))
            self.assertFalse(meta["qualification_success_inferred"])

    def test_results_malformed_json_root_duplicate_fields_and_row_limit_fail_closed(self):
        for raw in (b'[{', b'{}', b'null', b'[NaN]',
                    b'[{"case":"tcp-tunnel-2MiB","passed":false,"passed":true}]',
                    encoded([{"case": "tcp-tunnel-2MiB", "passed": True}] * 33)):
            with self.subTest(raw=raw[:20]), self.assertRaises(ValueError):
                p.project_matrix_results(raw)

    def test_oversized_lines_counted_and_global_bounds_fail_closed(self):
        with patch.object(p, "MAX_LINE_BYTES", 4):
            _, meta, _ = self.unpack(p.project_matrix_guard, b"QUIET\n")
            self.assertEqual(meta["omitted_by_reason"], {"oversized_line": 1})
        with patch.object(p, "MAX_INPUT_BYTES", 4), self.assertRaises(ValueError):
            p.project_private_worker(b"12345")
        with patch.object(p, "MAX_LINES", 1), self.assertRaises(ValueError):
            p.project_matrix_guard(b"HOLD\nQUIET\n")
        with patch.object(p, "MAX_RECORDS", 1), self.assertRaises(ValueError):
            p.project_matrix_guard(b"HOLD\nQUIET\n")

    def test_type_boundary_and_determinism(self):
        for function in (p.project_private_worker, p.project_matrix_guard, p.project_matrix_results):
            with self.assertRaises(TypeError):
                function("not bytes")
        raw = b"HOLD\nQUIET\n"
        self.assertEqual(p.project_matrix_guard(raw), p.project_matrix_guard(raw))


def busy_identity():
    current = {"pid": 400, "ppid": 300, "start_ticks": 1000}
    parent = {"pid": 300, "ppid": 1, "start_ticks": 900}
    root = {"pid": 1, "ppid": 0, "start_ticks": 1}
    snapshot = {
        "identity": current, "ignored_tree_member": True,
        "ancestry": [current, parent, root], "ancestry_stop": "root",
        "ignored_roots": [{"pid": 300, "identity": parent}], "ignored_roots_omitted": 0,
    }
    return {
        "schema": "host-quiet-busy-identity-v1", "pid": 400, "monitor_pid": 500,
        "monitor_ancestor_member": False,
        "before": copy.deepcopy(snapshot), "after": copy.deepcopy(snapshot),
        "live": {"status": "stable", "identity": copy.deepcopy(current), "cgroup_matches_monitor": True},
    }


class GuardIdentityTests(unittest.TestCase):
    def projected(self, body):
        raw = b"BUSY_IDENTITY " + encoded(body) + b"\n"
        output, metadata = p.project_matrix_guard(raw)
        self.assertFalse(metadata["qualification_success_inferred"])
        return output, metadata, json.loads(output), raw

    def assert_rejected(self, body):
        output, metadata, value, _ = self.projected(body)
        self.assertEqual(metadata["retained_records"], 0)
        self.assertEqual(metadata["omitted_by_reason"], {"malformed_known": 1})
        self.assertEqual(value["records"], [])
        self.assertNotIn(TOKEN.encode(), output)

    def test_stable_identity_is_independent_hash_bound_observation(self):
        body = busy_identity()
        _, metadata, value, raw = self.projected(body)
        record = value["records"][0]
        self.assertEqual(record["kind"], "guard_identity")
        self.assertEqual(record["value"], body)
        self.assertEqual(record["source_line"], 1)
        self.assertEqual(record["source_line_sha256"], hashlib.sha256(raw).hexdigest())
        self.assertEqual(metadata["source_sha256"], hashlib.sha256(raw).hexdigest())
        self.assertNotIn("attribution", record)
        self.assertNotIn("paired_pid", record)
        self.assertEqual(metadata["record_counts"], {"guard_identity": 1})

    def test_pid_reuse_is_retained_without_pairing_or_pass_inference(self):
        body = busy_identity()
        body["before"]["identity"]["start_ticks"] = 700
        body["before"]["ancestry"][0]["start_ticks"] = 700
        body["live"]["status"] = "changed"
        body["live"]["identity"]["start_ticks"] = 2000
        body["live"]["cgroup_matches_monitor"] = None
        raw = b"BUSY pid=400 cpu=25.0% core cmd=node\nBUSY_IDENTITY " + encoded(body) + b"\n"
        _, metadata = p.project_matrix_guard(raw)
        self.assertEqual(metadata["record_counts"], {"guard_busy": 1, "guard_identity": 1})
        self.assertFalse(metadata["qualification_success_inferred"])

    def test_unavailable_identity_and_null_root_are_observations(self):
        body = busy_identity()
        body["after"] = {"identity": None, "ignored_tree_member": False, "ancestry": [],
                         "ancestry_stop": "missing",
                         "ignored_roots": [{"pid": 300, "identity": None}], "ignored_roots_omitted": 0}
        body["live"] = {"status": "unavailable", "identity": None, "cgroup_matches_monitor": None}
        self.assertEqual(self.projected(body)[1]["retained_records"], 1)
        body["live"]["identity"] = copy.deepcopy(body["before"]["identity"])
        self.assertEqual(self.projected(body)[1]["retained_records"], 1)

    def test_unknown_keys_or_private_text_reject_entire_identity(self):
        paths = [(), ("before",), ("after",), ("live",), ("after", "identity"),
                 ("after", "ancestry", 0), ("after", "ignored_roots", 0),
                 ("after", "ignored_roots", 0, "identity")]
        for path in paths:
            with self.subTest(path=path):
                body = busy_identity()
                target = body
                for key in path:
                    target = target[key]
                target["private_token"] = TOKEN
                self.assert_rejected(body)

    def test_missing_keys_and_unknown_schema_or_states_rejected(self):
        for key in busy_identity():
            body = busy_identity()
            del body[key]
            self.assert_rejected(body)
        for path, value in [(("schema",), "host-quiet-busy-identity-v2"),
                            (("live", "status"), "verified"),
                            (("after", "ancestry_stop"), TOKEN),
                            (("before", "ancestry_stop"), [])]:
            body = busy_identity()
            target = body
            for key in path[:-1]:
                target = target[key]
            target[path[-1]] = value
            self.assert_rejected(body)

    def test_pid_integer_bounds_and_boolean_rejection(self):
        for field in ("pid", "monitor_pid"):
            for value in (0, -1, 1 << 31, True, 400.0, "400"):
                with self.subTest(field=field, value=value):
                    body = busy_identity()
                    body[field] = value
                    self.assert_rejected(body)
        for value in (0, None, "false"):
            body = busy_identity()
            body["monitor_ancestor_member"] = value
            self.assert_rejected(body)

    def test_identity_birth_parent_bounds_and_body_pid_match(self):
        for field, values in {
            "pid": (401, 0, True),
            "ppid": (-1, 1 << 31, True, "300"),
            "start_ticks": (-1, 1 << 64, True, 1.0, "1000"),
        }.items():
            for value in values:
                with self.subTest(field=field, value=value):
                    body = busy_identity()
                    body["after"]["identity"][field] = value
                    self.assert_rejected(body)

    def test_ancestry_wrong_start_broken_chain_duplicates_and_excess_rejected(self):
        bodies = []
        body = busy_identity()
        body["after"]["ancestry"][0]["pid"] = 401
        bodies.append(body)
        body = busy_identity()
        body["after"]["ancestry"][1]["pid"] = 301
        bodies.append(body)
        body = busy_identity()
        body["after"]["ancestry"].append(copy.deepcopy(body["after"]["ancestry"][0]))
        bodies.append(body)
        body = busy_identity()
        body["after"]["ancestry"] = [{"pid": 400 - i, "ppid": 399 - i, "start_ticks": i} for i in range(33)]
        bodies.append(body)
        for body in bodies:
            self.assert_rejected(body)

    def test_bounded_cycle_and_limit_stop_preserve_numeric_evidence(self):
        for stop in ("cycle", "limit"):
            body = busy_identity()
            count = 2 if stop == "cycle" else 32
            ancestry = [{"pid": 400 - i, "ppid": 399 - i, "start_ticks": i} for i in range(count)]
            if stop == "cycle":
                ancestry[-1]["ppid"] = ancestry[0]["pid"]
            body["after"]["ancestry"] = ancestry
            body["after"]["ancestry_stop"] = stop
            body["after"]["identity"] = copy.deepcopy(ancestry[0])
            body["live"]["identity"] = copy.deepcopy(ancestry[0])
            self.assertEqual(self.projected(body)[1]["retained_records"], 1)

    def test_snapshot_identity_must_equal_first_ancestry_birth_and_parent(self):
        for stage in ("before", "after"):
            for field in ("ppid", "start_ticks"):
                with self.subTest(stage=stage, field=field):
                    body = busy_identity()
                    body[stage]["identity"] = copy.deepcopy(body[stage]["identity"])
                    body[stage]["identity"][field] += 1
                    if stage == "after":
                        body["live"]["identity"] = copy.deepcopy(body[stage]["identity"])
                    self.assert_rejected(body)

    def test_snapshot_identity_absence_exactly_matches_empty_ancestry(self):
        for stage in ("before", "after"):
            for change in ("missing_identity", "missing_ancestry"):
                with self.subTest(stage=stage, change=change):
                    body = busy_identity()
                    if change == "missing_identity":
                        body[stage]["identity"] = None
                    else:
                        body[stage]["ancestry"] = []
                    body["live"] = {"status": "unavailable", "identity": None,
                                    "cgroup_matches_monitor": None}
                    self.assert_rejected(body)

    def test_ignored_root_pids_must_be_unique_even_with_different_birth_records(self):
        for stage in ("before", "after"):
            for different_birth in (False, True):
                with self.subTest(stage=stage, different_birth=different_birth):
                    body = busy_identity()
                    duplicate = copy.deepcopy(body[stage]["ignored_roots"][0])
                    if different_birth:
                        duplicate["identity"]["start_ticks"] += 1
                    body[stage]["ignored_roots"].append(duplicate)
                    self.assert_rejected(body)

    def test_ignored_root_pid_identity_types_and_count_bounds(self):
        for change in ("mismatch", "zero", "extra", "nine", "bool_omitted", "overflow_omitted", "not_bool"):
            body = busy_identity()
            snapshot = body["after"]
            if change == "mismatch":
                snapshot["ignored_roots"][0]["identity"]["pid"] = 301
            elif change == "zero":
                snapshot["ignored_roots"][0] = {"pid": 0, "identity": None}
            elif change == "extra":
                snapshot["ignored_roots"][0]["command"] = TOKEN
            elif change == "nine":
                snapshot["ignored_roots"] *= 9
            elif change == "bool_omitted":
                snapshot["ignored_roots_omitted"] = False
            elif change == "overflow_omitted":
                snapshot["ignored_roots_omitted"] = 1 << 32
            else:
                snapshot["ignored_tree_member"] = 1
            with self.subTest(change=change):
                self.assert_rejected(body)

    def test_stable_requires_exact_after_identity_and_boolean_cgroup(self):
        for change in ("null_identity", "new_birth", "new_parent", "no_after", "null_group", "int_group"):
            body = busy_identity()
            if change == "null_identity":
                body["live"]["identity"] = None
            elif change == "new_birth":
                body["live"]["identity"]["start_ticks"] += 1
            elif change == "new_parent":
                body["live"]["identity"]["ppid"] += 1
            elif change == "no_after":
                body["after"]["identity"] = None
            elif change == "null_group":
                body["live"]["cgroup_matches_monitor"] = None
            else:
                body["live"]["cgroup_matches_monitor"] = 1
            with self.subTest(change=change):
                self.assert_rejected(body)
        body = busy_identity()
        body["live"]["cgroup_matches_monitor"] = False
        self.assertEqual(self.projected(body)[1]["retained_records"], 1)

    def test_changed_unavailable_never_claim_cgroup_match(self):
        for state in ("changed", "unavailable"):
            for group in (True, False, 0, "same"):
                body = busy_identity()
                body["live"]["status"] = state
                body["live"]["cgroup_matches_monitor"] = group
                self.assert_rejected(body)
            body = busy_identity()
            body["live"]["status"] = state
            body["live"]["identity"] = None
            body["live"]["cgroup_matches_monitor"] = None
            self.assertEqual(self.projected(body)[1]["retained_records"], 1)

    def test_busy_identity_duplicate_keys_nonfinite_malformed_and_partial_rejected(self):
        good = encoded(busy_identity())
        duplicate = good.replace(b'"pid":400', b'"pid":400,"pid":400', 1)
        nonfinite = good.replace(b'"start_ticks":1000', b'"start_ticks":NaN', 1)
        for raw in (duplicate, nonfinite, b"{", good[:-1], b"null", b"[]"):
            _, metadata = p.project_matrix_guard(b"BUSY_IDENTITY " + raw + b"\n")
            self.assertEqual(metadata["retained_records"], 0)
            self.assertEqual(metadata["omitted_by_reason"], {"malformed_known": 1})


if __name__ == "__main__":
    unittest.main()

