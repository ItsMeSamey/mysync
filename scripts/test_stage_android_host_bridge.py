"""Main bridge edition filesystem tests, not a Cargo, collector or AGP test."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import stage_android_host_bridge as bridge


class HostBridgeEditionTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve() / "build"
        self.token = "1520c988-dbe1-45a7-bd22-16389df47c2f"
        self.ed = self.edition()
        self.kept = self.ed.retained
        self.put(self.kept, b"previous canonical")
        self.receipt = self.put(self.root.parent / "historical receipt.json", b"receipt operand")
        self.sibling = self.put(self.root / "generated/rustJni/debug/x86" / bridge.LIB, b"sibling")
        self.other = self.put(self.kept.parent / "other.so", b"another producer")
        self.flags = []

    def edition(self, v="debug", abi="arm64-v8a"):
        return bridge.Edition(self.root, v, abi, self.token)

    @staticmethod
    def roots(ed):
        d = ed.build / "generated/hostBridge" / ed.v / ed.abi
        return d / "jni", d / "assets"

    @staticmethod
    def put(p, data):
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
        return p

    @staticmethod
    def stamp(p):
        st = p.stat()
        return st.st_dev, st.st_ino, st.st_mode, st.st_size, st.st_nlink, st.st_mtime_ns, st.st_ctime_ns

    def collect(self, cmd, *, cwd, check):
        # Only orchestration is simulated. Real qualified receipt validation is
        # in android_rust_jni_notices.py; this suite never imports or executes it.
        self.assertEqual(cmd[:len(bridge.COLLECT) + 1], bridge.COLLECT + ["collect"])
        self.assertTrue(check)
        self.assertEqual(cwd, bridge.ROOT)
        flags = dict(zip(cmd[len(bridge.COLLECT)+1::2], cmd[len(bridge.COLLECT)+2::2], strict=True))
        self.flags.append(flags)
        lib = Path(flags["--jni"])
        manifest = Path(flags["--assets"]) / "legal/rust-jni/manifest.json"
        manifest.parent.mkdir(parents=True)
        bridge.write_json(manifest, {"producer_jni": {"filename": lib.name, "sha256": bridge.digest(lib),
                                                      "bytes": lib.stat().st_size}})
        (manifest.parent / "NOTICE").write_bytes(b"notice:" + lib.read_bytes())

    def reuse(self, ed=None):
        ed = ed or self.ed
        jni, assets = self.roots(ed)
        with patch.object(bridge.subprocess, "run", side_effect=self.collect):
            ed.admit(jni, assets, self.receipt)
        return jni / ed.abi / bridge.LIB, assets / "legal/rust-jni/NOTICE"

    def test_reuse_qualifies_exact_original_without_mutable_alias(self):
        protected = [self.kept, self.receipt, self.other, self.sibling]
        stamps = [self.stamp(p) for p in protected]
        packaged, notice = self.reuse()
        self.assertEqual(self.flags[-1]["--reuse-receipt"], str(self.receipt))
        self.assertEqual(self.flags[-1]["--jni"], str(self.kept))
        self.assertNotIn("--fresh-source", self.flags[-1])
        self.assertFalse(packaged.samefile(self.kept))
        self.assertEqual(packaged.read_bytes(), self.kept.read_bytes())
        self.assertEqual(notice.read_bytes(), b"notice:previous canonical")
        packaged.write_bytes(b"downstream changed its input")
        self.assertEqual(self.kept.read_bytes(), b"previous canonical")
        with self.assertRaisesRegex(ValueError, "changed edition"):
            self.reuse()
        self.assertEqual(stamps, [self.stamp(p) for p in protected])

    def test_fresh_edition_same_compiled_file_separate_package(self):
        def cargo(cmd, *, cwd, check):
            self.assertTrue(check)
            self.assertEqual(cwd, bridge.ROOT)
            self.assertEqual(cmd, ["cargo", "ndk", "-t", self.ed.abi, "-o", str(self.ed.work / "cargo"),
                                   "build", "--locked", "-p", "centeral-android-bridge", "--profile",
                                   "android-debug", "--features", "android-exit-host"])
            self.put(self.ed.work / "cargo" / self.ed.abi / bridge.LIB, b"new candidate")
        prev, _ = self.reuse()
        orig = [self.stamp(p) for p in (self.other, self.sibling)]
        with patch.object(bridge.subprocess, "check_output", return_value=b"before") as read, \
                patch.object(bridge.subprocess, "run", side_effect=cargo):
            self.ed.compile()
        read.assert_called_once_with(bridge.COLLECT + ["source-fingerprint"], cwd=bridge.ROOT)
        candidate = self.ed.work / "cargo" / self.ed.abi / bridge.LIB
        built_id = bridge.ident(candidate)
        with patch.object(bridge.subprocess, "run", side_effect=self.collect):
            self.ed.admit(*self.roots(self.ed), None)
        self.assertEqual(self.flags[-1]["--jni"], str(candidate))
        self.assertEqual(self.flags[-1]["--fresh-source"], str(self.ed.work / "source-before.json"))
        self.assertEqual((self.ed.slot / "source-before.json").read_bytes(), b"before")
        self.assertEqual(bridge.ident(self.kept), built_id)
        self.assertEqual(prev.read_bytes(), b"new candidate")
        self.assertFalse(prev.samefile(self.kept))
        self.assertEqual(orig, [self.stamp(p) for p in (self.other, self.sibling)])

    def test_failed_compile_preserves_old_edition_and_foreign_names(self):
        packaged, notice = self.reuse()
        old = [self.stamp(p) for p in (packaged, notice, self.kept, self.sibling, self.other)]
        def failure(cmd, **kw):
            self.put(Path(cmd[cmd.index("-o")+1]) / self.ed.abi / bridge.LIB, b"incomplete")
            raise subprocess.CalledProcessError(1, cmd)
        with patch.object(bridge.subprocess, "check_output", return_value=b"before"), \
                patch.object(bridge.subprocess, "run", side_effect=failure), \
                self.assertRaises(subprocess.CalledProcessError):
            self.ed.compile()
        self.assertEqual(old, [self.stamp(p) for p in (packaged, notice, self.kept, self.sibling, self.other)])
        self.assertFalse(self.ed.work.exists())

    def test_no_stale_ticket_or_failed_reuse(self):
        jni, assets = self.roots(self.ed)
        with self.assertRaises(FileNotFoundError):
            self.ed.admit(jni, assets, None)
        with patch.object(bridge.subprocess, "run", side_effect=ValueError("collector refused")), \
                self.assertRaisesRegex(ValueError, "collector refused"):
            self.ed.admit(jni, assets, self.receipt)
        self.assertFalse(jni.exists())
        self.assertFalse(assets.exists())
        self.assertEqual(self.kept.read_bytes(), b"previous canonical")
        self.ed.begin()
        with self.assertRaises(FileExistsError):
            self.ed.admit(jni, assets, self.receipt)
        self.assertTrue((self.ed.work / "owner.json").exists())

    def test_exception_after_replace_reverses_actual_prefix(self):
        work = self.root / "test-switch"
        work.mkdir()
        a = self.put(self.root/"package" / "A", b"old")
        b = self.put(self.root/"package" / "B", b"obsolete")
        c = self.root/"package" / "C"
        src = self.put(work/"new", b"new")
        ids = [bridge.ident(p) for p in (a, b)]
        replace = os.replace
        def fault(source, dst):
            replace(source, dst)
            if dst == c:
                raise OSError("after effective rename")
        with patch.object(bridge.os, "replace", side_effect=fault), self.assertRaisesRegex(OSError, "effective"):
            bridge.publish(work, self.root, {a: src, b: None, c: src})
        self.assertEqual(ids, [bridge.ident(p) for p in (a, b)])
        self.assertEqual((a.read_bytes(), b.read_bytes()), (b"old", b"obsolete"))
        self.assertFalse(c.exists())
        self.assertTrue((work / "rolled-back").exists())

    def test_rollback_collision_keeps_foreign_name_and_old_anchor(self):
        work = self.root / "test-collision"
        work.mkdir()
        dst = self.put(self.root/"prior", b"old")
        old_id = bridge.ident(dst)
        fresh = self.put(work/"candidate", b"new")
        foreign = self.put(work/"other", b"foreign")
        replace = os.replace
        def injected(src, target):
            replace(src, target)
            replace(foreign, target)
            raise OSError("foreign collision")
        with patch.object(bridge.os, "replace", side_effect=injected), self.assertRaises(bridge.Incomplete):
            bridge.publish(work, self.root, {dst: fresh})
        self.assertEqual(dst.read_bytes(), b"foreign")
        self.assertEqual(bridge.ident(work/"undo/0"), old_id)
        self.assertTrue((work/"switch.json").is_file())
        self.assertFalse((work/"rolled-back").exists())

    def test_variant_abi_fixture_and_unknown_sibling_isolation(self):
        self.assertEqual(set(bridge.ARGS), {"release", "qa", "debug"})
        with self.assertRaises(ValueError):
            self.edition("layoutFixture")
        a, _ = self.reuse()
        old = self.stamp(a)
        x86 = self.edition(abi="x86")
        x, _ = self.reuse(x86)
        self.assertNotEqual(a, x)
        self.assertEqual(x.read_bytes(), self.sibling.read_bytes())
        self.assertEqual(old, self.stamp(a))
        with self.assertRaises(ValueError):
            self.ed.source_dir(self.roots(x86)[0], "jni")
        with self.assertRaises(ValueError):
            self.ed.source_dir(self.kept.parent.parent, "jni")
        foreign = self.put(a.parent/"foreign.so", b"foreign")
        with self.assertRaisesRegex(ValueError, "changed edition"):
            self.reuse()
        self.assertEqual(foreign.read_bytes(), b"foreign")
