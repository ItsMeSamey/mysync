"""Offline regressions for restoring a clean source handoff."""

import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]


def load(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


prepare = load(ROOT / "scripts/prepare-source.py")
hygiene = load(ROOT / "scripts/check_repo_hygiene.py")
build = load(ROOT / "build-debug.py")


class SourcePreparationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.asset = self.root / "asset"
        self.payload = b"verified upstream bytes"
        self.digest = hashlib.sha256(self.payload).hexdigest()

    def test_bad_download_is_rejected_before_install(self):
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            prepare.restore(self.asset, self.digest, lambda: b"corrupt payload")
        self.assertFalse(self.asset.exists())
        self.assertEqual(list(self.root.iterdir()), [])

    def test_verified_file_is_reusable_without_network(self):
        prepare.restore(self.asset, self.digest, lambda: self.payload)
        with patch.object(prepare, "download") as download:
            prepare.restore(self.asset, self.digest, download)
            download.assert_not_called()
        self.assertEqual(self.asset.read_bytes(), self.payload)

    def test_existing_file_is_never_overwritten(self):
        self.asset.write_bytes(b"local bytes")
        with patch.object(prepare, "download") as download:
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                prepare.restore(self.asset, self.digest, download)
            download.assert_not_called()
        self.assertEqual(self.asset.read_bytes(), b"local bytes")

    def test_concurrent_writer_is_never_overwritten(self):
        def download():
            self.asset.write_bytes(b"concurrent bytes")
            return self.payload

        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            prepare.restore(self.asset, self.digest, download)
        self.assertEqual(self.asset.read_bytes(), b"concurrent bytes")
        self.assertEqual(list(self.root.iterdir()), [self.asset])

    def test_checkout_preflight_distinguishes_desktop_and_android_prerequisites(self):
        main = self.root / "centeral"
        main.mkdir()
        for relative in (
            "centeralsync/crates/centeralsync-core/Cargo.toml",
            "centeralssh/crates/centeralssh-core/Cargo.toml",
            "centeralssh/crates/centeralssh-host/Cargo.toml",
            "centeralssh/crates/process-wrap/Cargo.toml",
            "centeralsync/android/feature/build.gradle.kts",
        ):
            entry = self.root / relative
            entry.parent.mkdir(parents=True)
            entry.touch()
        with patch.object(build, "ROOT", main):
            for target in ("windows", "linux", "macos"):
                with self.subTest(target=target), self.assertRaisesRegex(SystemExit, "prepare-source.py font"):
                    build.validate_source_checkout(target)
            build.validate_source_checkout("android")
            (self.root / "centeralssh/crates/process-wrap/Cargo.toml").unlink()
            with self.assertRaisesRegex(SystemExit, r"handoff-sources\.json[\s\S]*process-wrap"):
                build.validate_source_checkout("android")

    def test_only_retained_vendor_source_is_exempt_from_tree_check(self):
        self.assertFalse(hygiene.in_generated_tree(Path("crates/vendor/enigo/src/lib.rs")))
        for path in (
            "vendor/enigo/src/lib.rs",
            "crates/vendor/unreviewed/src/lib.rs",
            "crates/vendor/enigo/target/foo",
            "crates/vendor/enigo/vendor/dependency/src/lib.rs",
        ):
            with self.subTest(path=path):
                self.assertTrue(hygiene.in_generated_tree(Path(path)))


if __name__ == "__main__":
    unittest.main()
