"""Host-only regressions for Rust JNI packaging provenance and exact notices."""

import io
import json
import os
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import android_rust_jni_notices as notices


class AndroidRustJniNoticeTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.scratch = Path(scratch.name)
        self.root = self.scratch / "centeral"
        self.jni = self.scratch / notices.LIBRARY
        self.assets = self.scratch / "assets"
        self.cargo = self.scratch / "cargo"
        self.package = self.root / "crates" / notices.PACKAGE
        self.package.mkdir(parents=True)
        self.rust = self.package / "lib.rs"
        self.rust.write_text("fn checked() {}\n")
        self.gnu = b"Main GPL-3.0-only fixture\n"
        self.apache = b"Imported license fixture\r\n"
        (self.root / "LICENSE").write_bytes(self.gnu)
        (self.root / "NOTICE").write_bytes(b"Main notice fixture\n")
        (self.root / "LICENSE-MIT").write_bytes(b"Historical root MIT file\n")
        (self.root / "Cargo.toml").write_text('[workspace]\n[workspace.package]\nlicense = "GPL-3.0-only"\n')
        (self.package / "Cargo.toml").write_text(
            f'[package]\nname = "{notices.PACKAGE}"\nversion = "1.0.0"\nlicense.workspace = true\n'
        )

        crate = "fixture-macro-1.0.0"
        registry = self.cargo / "registry"
        published = {
            "Cargo.toml": b'[package]\nname = "fixture-macro"\nversion = "1.0.0"\nlicense = "Apache-2.0"\n',
            "LICENSE-APACHE": self.apache,
        }
        unpacked = registry / "src" / "fixture-index" / crate
        unpacked.mkdir(parents=True)
        self.import_license = unpacked / "LICENSE-APACHE"
        archive = registry / "cache" / "fixture-index" / (crate + ".crate")
        archive.parent.mkdir(parents=True)
        with tarfile.open(archive, "w:gz") as stream:
            for name, data in published.items():
                (unpacked / name).write_bytes(data)
                item = tarfile.TarInfo(f"{crate}/{name}")
                item.size = len(data)
                stream.addfile(item, io.BytesIO(data))
        checksum = notices.sha(archive.read_bytes())
        (self.root / "Cargo.lock").write_text(
            f'version = 4\n\n[[package]]\nname = "{notices.PACKAGE}"\nversion = "1.0.0"\n\n'
            f'[[package]]\nname = "fixture-macro"\nversion = "1.0.0"\nsource = "{notices.REGISTRY}"\n'
            f'checksum = "{checksum}"\n\n'
            '[[package]]\nname = "unselected-dev"\nversion = "1.0.0"\n'
        )
        self.jni.write_bytes(b"\x7fELF\x02\x01" + bytes(10) + b"\x03\x00\xb7\x00" + b"fixture")
        self.tree = [f"{notices.PACKAGE} v1.0.0 ({self.package})",
                     "fixture-macro v1.0.0 (proc-macro)", "fixture-macro v1.0.0 (proc-macro) (*)"]
        self.recipe = notices.build_recipe("arm64-v8a", "debug")
        self.source = notices.source_fingerprint(self.root)
        self.receipt = self.scratch / "receipt.json"
        self.receipt.write_bytes(notices.json_bytes({
            "format": "centeral.android-rust-jni-reuse.v1", "source": self.source,
            "recipe": self.recipe, "jni": notices.checked_jni(self.jni, "arm64-v8a"),
            "producer_revision": "1" * 40, "equivalent_revision": "2" * 40,
            "evidence": {"reuse_chain_sha256": "3" * 64, "producer_receipt_sha256": "4" * 64,
                         "source_equivalence_sha256": "5" * 64},
        }))

    def stage(self, variant="debug", *, fresh_source=None):
        with patch.dict(os.environ, {"CARGO_HOME": str(self.cargo)}), patch.object(
            notices, "cargo_lines", return_value=("cargo fixture", self.tree)
        ):
            return notices.stage(self.root, self.assets, "arm64-v8a", variant, self.jni,
                                 receipt=self.receipt if fresh_source is None else None, fresh_source=fresh_source)

    def test_cargo_command_selects_one_locked_android_target_and_normal_and_build_edges(self):
        with patch.object(notices.subprocess, "check_output", side_effect=["first\n", "cargo fixture\n"]) as cargo:
            self.assertEqual(notices.cargo_lines(self.root, self.recipe), ("cargo fixture", ["first"]))
        invocation = cargo.call_args_list[0].args[0]
        self.assertEqual(invocation[:4], ["cargo", "tree", "--locked", "--offline"])
        self.assertEqual(invocation[invocation.index("--package") + 1], notices.PACKAGE)
        self.assertEqual(invocation[invocation.index("--target") + 1], "aarch64-linux-android")
        self.assertEqual(invocation[invocation.index("--features") + 1], f"{notices.PACKAGE}/android-exit-host")
        self.assertEqual(invocation[invocation.index("--edges") + 1], "normal,build")

    def test_selected_inputs_keep_exact_first_party_and_imported_notices(self):
        path = self.stage()
        generated = json.loads(path.read_bytes())
        self.assertEqual(generated["producer"]["kind"], "qualified-retained")
        self.assertEqual(generated["source"], self.source)
        packages = {package["name"]: package for package in generated["packages"]}
        self.assertEqual(set(packages), {notices.PACKAGE, "fixture-macro"})
        for package, license_bytes in [(packages[notices.PACKAGE], self.gnu), (packages["fixture-macro"], self.apache)]:
            emitted = {(path.parent / entry["path"]).read_bytes() for entry in package["files"]}
            self.assertIn(license_bytes, emitted)
            self.assertNotIn(b"Historical root MIT file\n", emitted)
        self.assertEqual(packages[notices.PACKAGE]["license_expression"], "GPL-3.0-only")
        self.assertEqual(packages["fixture-macro"]["license_expression"], "Apache-2.0")

    def test_wrong_profile_source_or_producer_bytes_are_rejected(self):
        with self.assertRaisesRegex(ValueError, "match the current inputs"):
            self.stage("release")
        self.jni.write_bytes(self.jni.read_bytes() + b"changed")
        with self.assertRaisesRegex(ValueError, "match the current inputs"):
            self.stage()
        self.jni.write_bytes(self.jni.read_bytes().removesuffix(b"changed"))
        self.rust.write_text("fn changed() {}\n")
        with self.assertRaisesRegex(ValueError, "match the current inputs"):
            self.stage()
        self.assertFalse((self.assets / notices.SUBTREE).exists())

    def test_tampered_cargo_cache_never_replaces_the_previous_manifest(self):
        path = self.stage()
        previous = path.read_bytes()
        self.import_license.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "differs from the locked crate"):
            self.stage()
        self.assertEqual(path.read_bytes(), previous)

    def test_fresh_uses_before_build_source_fingerprint(self):
        before = self.scratch / "before.json"
        before.write_bytes(notices.json_bytes(self.source))
        path = self.stage(fresh_source=before)
        self.assertEqual(json.loads(path.read_bytes())["producer"]["kind"], "fresh")
        self.rust.write_text("fn changed() {}\n")
        with self.assertRaisesRegex(ValueError, "changed after"):
            self.stage(fresh_source=before)

    def test_apk_verification_fails_for_extra_or_modified_notice_entries(self):
        self.stage()
        apk = self.scratch / "fixture.apk"
        jni_entry = f"lib/arm64-v8a/{notices.LIBRARY}"
        legal = self.assets / notices.SUBTREE
        manifest_entry = f"assets/{notices.SUBTREE.as_posix()}/manifest.json"
        for extra, modified in [(False, False), (True, False), (False, True)]:
            with zipfile.ZipFile(apk, "w") as archive:
                archive.writestr(jni_entry, self.jni.read_bytes())
                archive.writestr("assets/legal/android-runtime/manifest.json", b"Other ownership")
                for path in legal.rglob("*"):
                    if path.is_file():
                        entry = "assets/" + path.relative_to(self.assets).as_posix()
                        content = b"changed" if modified and entry == manifest_entry else path.read_bytes()
                        archive.writestr(entry, content)
                if extra:
                    archive.writestr(f"assets/{notices.SUBTREE.as_posix()}/unlisted", b"Extra")
            if modified or extra:
                with self.assertRaisesRegex(ValueError, "APK Rust"):
                    notices.verify(apk, self.assets, self.jni)
            else:
                notices.verify(apk, self.assets, self.jni)


if __name__ == "__main__":
    unittest.main()
