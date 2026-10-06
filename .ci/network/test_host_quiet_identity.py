import contextlib
import io
import json
from pathlib import Path
import runpy
import unittest
from unittest.mock import patch

HQ = runpy.run_path(str(Path(__file__).with_name("tools") / "host-quiet"), run_name="host_quiet_test_source")
G = HQ["busy_once"].__globals__


def stat_text(pid, comm, ppid, ticks=3, start=50):
    fields = ["S", str(ppid)] + ["0"] * 18
    fields[11], fields[12], fields[19] = str(ticks), "2", str(start)
    return str(pid) + " (" + comm + ") " + " ".join(fields) + "\n"


def row(ppid, ticks=0, command="worker", start=50):
    return ppid, ticks, "S", command, start


class IdentityTests(unittest.TestCase):
    def test_stat_comm_spaces_and_parentheses_keep_kernel_field_positions(self):
        for comm in ("worker", "worker parent", "worker) parent", "nested (worker) name", "( )"):
            self.assertEqual(HQ["proc_stat_fields"](stat_text(20, comm, 10)), (10, 5, "S", 50))
        with self.assertRaises(ValueError):
            HQ["proc_stat_fields"]("20 missing-parentheses S 10")

    def test_snapshot_does_not_drop_parent_with_spaced_comm(self):
        values = {"/proc/100/stat": stat_text(100, "root", 1), "/proc/200/stat": stat_text(200, "owned (parent) name", 100),
                  "/proc/300/stat": stat_text(300, "worker", 200)}
        def opened(path, mode="r"):
            return io.BytesIO(b"owned-command\0") if mode == "rb" else io.StringIO(values[path])
        with patch.object(G["os"], "listdir", return_value=["100", "200", "300", "self"]), patch.dict(G, {"open": opened}):
            snapshot = HQ["proc_snapshot"]()
        self.assertEqual(set(snapshot), {100, 200, 300})
        self.assertEqual(HQ["tree_pids"](snapshot, (100,)), {100, 200, 300})

    def test_guard_ancestors_use_the_same_correct_parser(self):
        values = {"/proc/300/stat": stat_text(300, "child", 200), "/proc/200/stat": stat_text(200, "parent ) name", 100),
                  "/proc/100/stat": stat_text(100, "root", 0)}
        with patch.dict(G, {"open": lambda path: io.StringIO(values[path])}):
            self.assertEqual(HQ["ancestor_pids"](300), {100, 200, 300})

    def busy(self, before, after, *, ignores=(), allow=(), roots=(100,)):
        stable = lambda pid, expected: {"status": "stable", "identity": expected, "cgroup_matches_monitor": False}
        with patch.dict(G, {"proc_snapshot": unittest.mock.Mock(side_effect=[before, after]),
                           "ancestor_pids": lambda pid: {999, 1}, "live_identity": stable,
                           "open": lambda path: io.StringIO("100.0 0.0\n")}), \
                patch.object(G["time"], "sleep"), patch.object(G["os"], "getpid", return_value=999):
            return HQ["busy_once"](0.1, 0.25, ignores, allow, roots)

    def test_owned_descendants_remain_exempt_and_foreign_busy_still_aborts(self):
        before = {100: row(1), 200: row(100), 300: row(200), 400: row(1)}
        after = {**before, 300: row(200, 100), 400: row(1, 7)}
        rows = self.busy(before, after)
        self.assertEqual([r[0] for r in rows], [400])
        self.assertAlmostEqual(rows[0][1], 7 / G["HZ"] / .1)
        identity = rows[0][3]
        self.assertFalse(identity["before"]["ignored_tree_member"])
        self.assertFalse(identity["after"]["ignored_tree_member"])
        self.assertEqual(identity["after"]["ignored_roots"][0]["pid"], 100)

    def test_existing_substring_and_explicit_pid_exemptions_are_preserved(self):
        before = {100: row(1), 400: row(1, command="ignored-pattern"), 500: row(1)}
        after = {**before, 400: row(1, 100, "ignored-pattern"), 500: row(1, 100)}
        self.assertEqual(self.busy(before, after, ignores=("ignored-pattern",), allow=(500,)), [])

    def test_below_threshold_stays_quiet(self):
        before, after = {400: row(1)}, {400: row(1, 1)}
        self.assertEqual(self.busy(before, after), [])

    def test_union_of_before_and_after_trees_is_preserved(self):
        before = {100: row(1), 300: row(100)}
        after = {100: row(1), 300: row(1, 100)}
        self.assertEqual(self.busy(before, after), [])

    def test_missing_intermediate_is_reported_without_new_exemption(self):
        before, after = {100: row(1), 300: row(200)}, {100: row(1), 300: row(200, 7)}
        rows = self.busy(before, after)
        self.assertEqual([r[0] for r in rows], [300])
        self.assertEqual(rows[0][3]["after"]["ancestry_stop"], "missing")
        self.assertEqual(rows[0][3]["after"]["ancestry"], [{"pid": 300, "ppid": 200, "start_ticks": 50}])

    def test_ancestry_and_ignored_root_observation_bounds(self):
        snapshot = {pid: row(pid - 1) for pid in range(1, 60)}
        value = HQ["identity_sample"](snapshot, 59, range(1, 12), set())
        self.assertEqual(len(value["ancestry"]), 32)
        self.assertEqual(value["ancestry_stop"], "limit")
        self.assertEqual(len(value["ignored_roots"]), 8)
        self.assertEqual(value["ignored_roots_omitted"], 3)

    def test_cycle_and_missing_snapshot_are_explicit(self):
        cycle = HQ["identity_sample"]({10: row(20), 20: row(10)}, 10, (), set())
        self.assertEqual(cycle["ancestry_stop"], "cycle")
        missing = HQ["identity_sample"]({}, 10, (20,), set())
        self.assertIsNone(missing["identity"])
        self.assertEqual(missing["ancestry"], [])
        self.assertEqual(missing["ancestry_stop"], "missing")

    def test_exact_cgroup_boolean_requires_stable_birth_and_parent(self):
        expected = {"pid": 20, "ppid": 10, "start_ticks": 50}
        for path, equal in (("/owned", True), ("/foreign", False)):
            sequence = [stat_text(20, "worker", 10), "0::/owned\n", "0::" + path + "\n", stat_text(20, "worker", 10)]
            with patch.dict(G, {"bounded_proc_read": unittest.mock.Mock(side_effect=sequence)}):
                observed = HQ["live_identity"](20, expected)
            self.assertEqual(observed, {"status": "stable", "identity": expected, "cgroup_matches_monitor": equal})
            self.assertNotIn(path, json.dumps(observed))

    def test_reused_pid_before_read_has_no_cgroup_claim(self):
        expected = {"pid": 20, "ppid": 10, "start_ticks": 50}
        with patch.dict(G, {"bounded_proc_read": unittest.mock.Mock(return_value=stat_text(20, "new", 10, start=60))}):
            observed = HQ["live_identity"](20, expected)
        self.assertEqual(observed["status"], "changed")
        self.assertIsNone(observed["cgroup_matches_monitor"])

    def test_reparenting_during_read_has_no_cgroup_claim(self):
        expected = {"pid": 20, "ppid": 10, "start_ticks": 50}
        sequence = [stat_text(20, "worker", 10), "0::/owned\n", "0::/owned\n", stat_text(20, "worker", 1)]
        with patch.dict(G, {"bounded_proc_read": unittest.mock.Mock(side_effect=sequence)}):
            observed = HQ["live_identity"](20, expected)
        self.assertEqual(observed["status"], "changed")
        self.assertIsNone(observed["cgroup_matches_monitor"])

    def test_disappearing_process_keeps_unavailable_observation(self):
        with patch.dict(G, {"bounded_proc_read": unittest.mock.Mock(side_effect=FileNotFoundError)}):
            observed = HQ["live_identity"](20, {"pid": 20, "ppid": 10, "start_ticks": 50})
        self.assertEqual(observed, {"status": "unavailable", "identity": None, "cgroup_matches_monitor": None})

    def test_ambiguous_cgroup_cannot_be_an_exact_match(self):
        with self.assertRaises(ValueError):
            HQ["unified_cgroup"]("0::/one\n0::/two\n")
        with patch.dict(G, {"open": lambda path: io.StringIO("oversized")}), self.assertRaises(ValueError):
            HQ["bounded_proc_read"]("synthetic", 2)

    def test_print_retains_old_busy_line_and_adds_only_numeric_identity(self):
        before, after = {400: row(1, command="worker --token=SECRET")}, {400: row(1, 7, "worker --token=SECRET")}
        rows = self.busy(before, after)
        capture = io.StringIO()
        with contextlib.redirect_stdout(capture):
            HQ["print_busy"](rows)
        lines = capture.getvalue().splitlines()
        self.assertEqual(len(lines), 2)
        self.assertTrue(lines[0].startswith("BUSY pid=400 cpu="))
        self.assertTrue(lines[1].startswith("BUSY_IDENTITY "))
        self.assertNotIn("SECRET", lines[1])
        self.assertNotIn("command", lines[1])
        self.assertNotIn("/owned", lines[1])
        self.assertEqual(json.loads(lines[1].split(" ", 1)[1])["pid"], 400)


if __name__ == "__main__":
    unittest.main()
