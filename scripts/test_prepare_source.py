"""Offline regressions for preparing verified source assets."""

import hashlib
import io
import os
from contextlib import redirect_stderr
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
            with self.assertRaisesRegex(SystemExit, r"source-pins\.json[\s\S]*process-wrap"):
                build.validate_source_checkout("android")

    def test_font_input_uses_verified_tracked_source_without_network(self):
        source = self.root / prepare.FONT_INPUT_PATH
        source.parent.mkdir(parents=True)
        source.write_bytes(self.payload)
        with patch.object(prepare, "ROOT", self.root), patch.object(prepare, "FONT_INPUT_HASH", self.digest), \
                patch.object(prepare, "download") as download:
            self.assertEqual(prepare.font_input(), self.payload)
            download.assert_not_called()

    def test_bad_tracked_font_input_is_not_replaced_by_download(self):
        source = self.root / prepare.FONT_INPUT_PATH
        source.parent.mkdir(parents=True)
        source.write_bytes(b"changed source")
        with patch.object(prepare, "ROOT", self.root), patch.object(prepare, "FONT_INPUT_HASH", self.digest), \
                patch.object(prepare, "download") as download:
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                prepare.font_input()
            download.assert_not_called()
        self.assertEqual(source.read_bytes(), b"changed source")

    def test_missing_font_input_uses_the_pinned_download(self):
        with patch.object(prepare, "ROOT", self.root), \
                patch.object(prepare, "download", return_value=self.payload) as download:
            self.assertEqual(prepare.font_input(), self.payload)
            download.assert_called_once_with(prepare.FONT_INPUT_URL, prepare.FONT_INPUT_HASH)

    def test_tracked_font_exception_requires_exact_source_mode_and_license(self):
        font = (ROOT / hygiene.SOURCE_FONT).read_bytes()
        license_bytes = (ROOT / hygiene.SOURCE_FONT_LICENSE).read_bytes()
        source = self.root / hygiene.SOURCE_FONT
        license_file = self.root / hygiene.SOURCE_FONT_LICENSE
        source.parent.mkdir(parents=True)
        source.write_bytes(font)
        source.chmod(0o644)
        license_file.write_bytes(license_bytes)
        license_file.chmod(0o644)
        (self.root / ".gitignore").write_text("/assets/SpaceGrotesk.ttf\n")
        for name in ("LICENSE", "NOTICE", "THIRD_PARTY_LICENSES.md"):
            (self.root / name).touch()
        tracked = {
            hygiene.SOURCE_FONT: ("100644", "a1b2e6c26093066510a31147e7aec9abdc8d6c5e"),
            hygiene.SOURCE_FONT_LICENSE: ("100644", "cb512b9af44ff61e75e1aad387b7424cdfab36a3"),
        }
        def stage_output(argv):
            self.assertEqual(argv, ["git", "ls-files", "--stage", "-z"])
            return b"".join(f"{mode} {oid} 0\t{path}\0".encode()
                            for path, (mode, oid) in tracked.items())
        previous = Path.cwd()
        os.chdir(self.root)
        try:
            with patch.object(hygiene.subprocess, "check_output", side_effect=stage_output), redirect_stderr(io.StringIO()) as errors:
                self.assertEqual(hygiene.main(), 0, errors.getvalue())
                source.write_bytes(bytes([font[0] ^ 1]) + font[1:])
                self.assertEqual(hygiene.main(), 1)
                source.write_bytes(font)
                for other in (Path("assets/other.ttf"), Path("assets/SpaceGrotesk.ttf")):
                    with self.subTest(other=other):
                        other.write_bytes(font)
                        tracked[other] = ("100644", "a1b2e6c26093066510a31147e7aec9abdc8d6c5e")
                        self.assertEqual(hygiene.main(), 1)
                        del tracked[other]
                        other.unlink()
                tracked[hygiene.SOURCE_FONT] = ("100755", "a1b2e6c26093066510a31147e7aec9abdc8d6c5e")
                self.assertEqual(hygiene.main(), 1)
                tracked[hygiene.SOURCE_FONT] = ("100644", "a1b2e6c26093066510a31147e7aec9abdc8d6c5e")
                for path in (hygiene.SOURCE_FONT, hygiene.SOURCE_FONT_LICENSE):
                    with self.subTest(wrong_staged_oid=path):
                        original = tracked[path]
                        tracked[path] = ("100644", "0" * 40)
                        self.assertEqual(hygiene.main(), 1)
                        tracked[path] = original
                del tracked[hygiene.SOURCE_FONT_LICENSE]
                self.assertEqual(hygiene.main(), 1)
                tracked[hygiene.SOURCE_FONT_LICENSE] = ("100644", "cb512b9af44ff61e75e1aad387b7424cdfab36a3")
                license_file.write_bytes(license_bytes + b"changed")
                self.assertEqual(hygiene.main(), 1)
                license_file.write_bytes(license_bytes)
                source.unlink()
                source.symlink_to(license_file)
                self.assertEqual(hygiene.main(), 1)
                source.unlink()
                source.write_bytes(font)
                source.chmod(0o644)
                self.assertEqual(hygiene.main(), 0, errors.getvalue())
        finally:
            os.chdir(previous)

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
