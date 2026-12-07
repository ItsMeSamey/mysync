"""Small notice-only tests; no Cargo, helper, installer, or application execution."""
import contextlib
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("notice_packager", ROOT / "scripts/package-linux.py")
PACKAGE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PACKAGE)
KEYS = ("accesskit_windows@0.35.1", "clipboard-win@5.4.1", "gl_generator@0.14.0", "khronos_api@3.1.0")
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


class WindowsRegistryNoticeTests(unittest.TestCase):
    @contextlib.contextmanager
    def fixture(self, key):
        # Mock only synthetic crate fingerprints. Catalog, lock, notice and output
        # bytes are real; tests need neither a registry cache nor network access.
        note = json.loads(PACKAGE.NOTICE_CATALOG.read_text())[key]
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = base / "published"
            source.mkdir()
            fingerprints = {}
            for name, fingerprint in note["source_fingerprints"].items():
                path = source / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("synthetic " + name + "\n")
                fingerprints[path] = fingerprint
            package = {"id": REGISTRY + "#" + key, "source": REGISTRY,
                       "name": note["name"], "version": note["version"],
                       "license": note["declared_license"], "repository": note["repository_declared"],
                       "homepage": note["homepage_declared"], "authors": note["authors_declared"],
                       "manifest_path": str(source / "Cargo.toml")}
            metadata = {"packages": [package], "resolve": {"nodes": [{"id": package["id"], "deps": []}]}}
            real_digest = PACKAGE.digest
            def digest(path):
                PACKAGE.regular(path)
                return fingerprints[path] if path in fingerprints else real_digest(path)
            with mock.patch.object(PACKAGE, "digest", side_effect=digest):
                yield base, package, metadata, note, fingerprints

    def test_exact_windows_supplements_copy_bytes_and_preserve_import_licenses(self):
        expected = ("MIT OR Apache-2.0", "BSL-1.0", "Apache-2.0", "Apache-2.0")
        for key, license_expression in zip(KEYS, expected):
            with self.subTest(package=key), self.fixture(key) as (base, package, metadata, note, _):
                output = base / "output"
                PACKAGE.package_dependency_notices(metadata, output, root_packages=(package["name"],))
                row, = json.loads((output / "share/dependency-notices.json").read_text())
                self.assertEqual(row["license_expression"], license_expression)
                self.assertEqual(row["license_provenance"], note)
                self.assertEqual(len(row["files"]), len(note["files"]))
                expected_bytes = {item["sha256"]: (PACKAGE.NOTICE_CATALOG.parent / item["path"]).read_bytes()
                                  for item in note["files"]}
                for item in row["files"]:
                    self.assertEqual((output / item["path"]).read_bytes(), expected_bytes[item["sha256"]])
                self.assertNotIn("GPL", row["license_expression"])

    def test_windows_supplements_reject_changed_license_and_package_fingerprint(self):
        for key in KEYS:
            with self.subTest(package=key), self.fixture(key) as (_, package, _, note, fingerprints):
                directory = Path(package["manifest_path"]).parent
                package["license"] = "GPL-3.0-only"
                with self.assertRaisesRegex(ValueError, "declaration mismatch"):
                    PACKAGE.locked_registry_notices(package, directory)
                package["license"] = note["declared_license"]
                fingerprints[next(iter(fingerprints))] = "0" * 64
                with self.assertRaisesRegex(ValueError, "fingerprint mismatch"):
                    PACKAGE.locked_registry_notices(package, directory)

    def test_windows_supplements_require_matching_lock_and_exact_text(self):
        for key in KEYS:
            with self.subTest(package=key), self.fixture(key) as (base, package, _, note, fingerprints):
                directory = Path(package["manifest_path"]).parent
                repository = base / "repository"
                repository.mkdir()
                (repository / "Cargo.lock").write_text((ROOT / "Cargo.lock").read_text().replace(note["registry_checksum"], "0" * 64))
                with mock.patch.object(PACKAGE, "ROOT", repository), self.assertRaisesRegex(ValueError, "lock record mismatch"):
                    PACKAGE.locked_registry_notices(package, directory)
                fingerprints[PACKAGE.NOTICE_CATALOG.parent / note["files"][0]["path"]] = "0" * 64
                with self.assertRaisesRegex(ValueError, "notice text mismatch"):
                    PACKAGE.locked_registry_notices(package, directory)


if __name__ == "__main__":
    unittest.main()
