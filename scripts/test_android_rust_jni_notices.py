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
        self.mit = b"Main MIT fixture\n"
        self.apache = b"Imported license fixture\r\n"
        (self.root / "LICENSE").write_bytes(self.mit)
        (self.root / "NOTICE").write_bytes(b"Main notice fixture\n")
        (self.root / "LICENSE-MIT").write_bytes(b"Historical root MIT file\n")
        (self.root / "Cargo.toml").write_text('[workspace]\n[workspace.package]\nlicense = "MIT"\n')
        (self.package / "Cargo.toml").write_text(
            f'[package]\nname = "{notices.PACKAGE}"\nversion = "1.0.0"\nlicense.workspace = true\n'
        )

        crate = "fixture-macro-1.0.0"
        registry = self.cargo / "registry"
        published = {
            "Cargo.toml": b'[package]\nname = "fixture-macro"\nversion = "1.0.0"\nlicense = "Apache-2.0"\n',
            "LICENSE-APACHE": self.apache,
            "NOTICE": self.apache,  # distinct attribution, identical signed text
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
        # Header-only ABI fixture (not a loadable DSO), plus a changeable tail.
        header = bytearray(64)
        header[:7] = b"\x7fELF\x02\x01\x01"
        header[16:24] = b"\x03\x00\xb7\x00\x01\x00\x00\x00"
        header[52:54] = (64).to_bytes(2, "little")
        self.jni.write_bytes(header + b"fixture")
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
        self.assertEqual(invocation[invocation.index("--features") + 1], f"{notices.PACKAGE}/android-exit-host,{notices.PACKAGE}/android-native-specialized")
        self.assertEqual(invocation[invocation.index("--edges") + 1], "normal,build")

    def test_selected_inputs_keep_exact_first_party_and_imported_notices(self):
        path = self.stage()
        generated = json.loads(path.read_bytes())
        self.assertEqual(generated["producer"]["kind"], "qualified-retained")
        self.assertEqual(generated["source"], self.source)
        packages = {package["name"]: package for package in generated["packages"]}
        self.assertEqual(set(packages), {notices.PACKAGE, "fixture-macro"})
        for package, license_bytes in [(packages[notices.PACKAGE], self.mit), (packages["fixture-macro"], self.apache)]:
            emitted = {(path.parent / entry["path"]).read_bytes() for entry in package["files"]}
            self.assertIn(license_bytes, emitted)
            self.assertNotIn(b"Historical root MIT file\n", emitted)
        self.assertEqual(packages[notices.PACKAGE]["license_expression"], "MIT")
        self.assertEqual(packages["fixture-macro"]["license_expression"], "Apache-2.0")
        self.assertEqual(generated["format"], "centeral.android-rust-jni-notices.v2")
        duplicate = packages["fixture-macro"]["files"]
        self.assertEqual(len(duplicate), 2)
        self.assertEqual({row["original_filename"] for row in duplicate}, {"LICENSE-APACHE", "NOTICE"})
        self.assertEqual(len({row["original_path"] for row in duplicate}), 2)
        self.assertEqual(len({row["path"] for row in duplicate}), 1)
        self.assertEqual({row["path"] for row in duplicate},
                         {f"share/dependency-notices/sha256/{notices.sha(self.apache)}"})
        entry = (f"lib/arm64-v8a/{notices.LIBRARY}", self.jni.read_bytes())
        notices.verify(self.write_apk([entry]), self.assets, self.jni)

    def test_exact_owned_operation_codec_inherits_workspace_mit_not_foreign_alias(self):
        name = "mysync-operation-codec"
        codec = self.root / "crates" / name
        codec.mkdir()
        manifest = '[package]\nname = "mysync-operation-codec"\nversion = "0.1.0"\nlicense.workspace = true\n'
        (codec / "Cargo.toml").write_text(manifest)
        with (self.root / "Cargo.lock").open("a") as lock:
            lock.write('\n[[package]]\nname = "mysync-operation-codec"\nversion = "0.1.0"\n')
        self.tree.append(f"{name} v0.1.0 ({codec})")
        before = self.scratch / "codec-before.json"
        before.write_bytes(notices.json_bytes({"source": notices.source_fingerprint(self.root), "recipe": self.recipe}))
        path = self.stage(fresh_source=before)
        rows = {row["name"]: row for row in json.loads(path.read_bytes())["packages"]}
        owned = rows[name]
        self.assertEqual(owned["license_expression"], "MIT")
        self.assertEqual({row["original_filename"] for row in owned["files"]}, {"LICENSE", "NOTICE"})
        self.assertEqual({(path.parent / row["path"]).read_bytes() for row in owned["files"]},
                         {self.mit, (self.root / "NOTICE").read_bytes()})
        self.assertEqual({row["path"] for row in owned["files"]},
                         {row["path"] for row in rows[notices.PACKAGE]["files"]})
        previous = path.read_bytes()
        # Same name/expression elsewhere is not authority to inherit first-party bytes.
        foreign = self.root / "crates" / "foreign" / name
        foreign.mkdir(parents=True)
        (foreign / "Cargo.toml").write_text(manifest)
        self.tree[-1] = f"{name} v0.1.0 ({foreign})"
        before.write_bytes(notices.json_bytes({"source": notices.source_fingerprint(self.root), "recipe": self.recipe}))
        with self.assertRaisesRegex(ValueError, "No actual license file found for mysync-operation-codec"):
            self.stage(fresh_source=before)
        self.assertEqual(path.read_bytes(), previous)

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

    def test_old_or_other_variant_receipts_do_not_admit_specialized_bridge(self):
        old=json.loads(self.receipt.read_bytes())
        old["recipe"]["features"]=["android-exit-host"]
        self.receipt.write_bytes(notices.json_bytes(old))
        with self.assertRaisesRegex(ValueError,"match the current inputs"):
            self.stage()
        before=self.scratch/"before.json"
        for proof in (self.source, {"source":self.source,"recipe":old["recipe"]},
                      {"source":self.source,"recipe":notices.build_recipe("arm64-v8a","qa")}):
            before.write_bytes(notices.json_bytes(proof))
            with self.subTest(proof=proof), self.assertRaisesRegex(ValueError,"exact recipe"):
                self.stage(fresh_source=before)
        self.assertFalse((self.assets/notices.SUBTREE).exists())

    def test_apk_rejects_old_recipe_even_if_binary_and_notice_bytes_match(self):
        path=self.stage()
        manifest=json.loads(path.read_bytes())
        manifest["recipe"]["features"]=["android-exit-host"]
        path.write_bytes(notices.json_bytes(manifest))
        apk=self.write_apk([(f"lib/arm64-v8a/{notices.LIBRARY}",self.jni.read_bytes())])
        with self.assertRaisesRegex(ValueError,"current exact Android variant"):
            notices.verify(apk,self.assets,None)

    def test_fresh_uses_before_build_source_fingerprint(self):
        before = self.scratch / "before.json"
        before.write_bytes(notices.json_bytes({"source":self.source,"recipe":self.recipe}))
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

    def write_apk(self, bridges, compression=zipfile.ZIP_DEFLATED):
        apk = self.scratch / "fixture.apk"
        with zipfile.ZipFile(apk, "w", compression=compression) as z:
            for name, data in bridges:
                z.writestr(name, data)
            for path in (self.assets / notices.SUBTREE).rglob("*"):
                if path.is_file():
                    z.write(path, "assets/" + path.relative_to(self.assets).as_posix())
        return apk

    def test_unstripped_producer_or_exact_trusted_poststrip_input(self):
        # Equal length/ABI and identical full chunks; only the LAST byte differs.
        produced = self.jni.read_bytes() + bytes(2 * notices._VERIFY_CHUNK) + b"P"
        self.jni.write_bytes(produced)
        before = self.scratch / "before.json"
        before.write_bytes(notices.json_bytes({"source":self.source,"recipe":self.recipe}))
        self.stage(fresh_source=before)
        entry = f"lib/arm64-v8a/{notices.LIBRARY}"
        apk = self.write_apk([(entry, produced), ("lib/x86/libunrelated.so", b"other owner")])
        notices.verify(apk, self.assets, None)
        stripped = produced[:-1] + b"S"
        apk = self.write_apk([(entry, stripped)])
        with self.assertRaisesRegex(ValueError, "--packaged-jni"):
            notices.verify(apk, self.assets, None)
        agp = self.scratch / "agp" / notices.LIBRARY
        agp.parent.mkdir()
        agp.write_bytes(stripped)
        notices.verify(apk, self.assets, agp)
        for bad in (produced, stripped[:-1], stripped + b"X", b""):
            with self.subTest(tail=bad[-1:], size=len(bad)):
                agp.write_bytes(bad)
                with self.assertRaisesRegex(ValueError, "AGP packaging input"):
                    notices.verify(apk, self.assets, agp)
        wrong_name = agp.with_name("wrong.so")
        wrong_name.write_bytes(stripped)
        with self.assertRaisesRegex(ValueError, notices.LIBRARY):
            notices.verify(apk, self.assets, wrong_name)

    def test_jni_manifest_identity_and_elf_header_are_independent(self):
        path = self.stage()
        manifest = json.loads(path.read_bytes())
        ident = manifest["producer_jni"]
        original = self.jni.read_bytes()
        entry = f"lib/arm64-v8a/{notices.LIBRARY}"
        for field, value in (("filename", "wrong.so"), ("bytes", len(original) + 1), ("sha256", "0" * 64)):
            with self.subTest(field=field):
                manifest["producer_jni"] = {**ident, field: value}
                path.write_bytes(notices.json_bytes(manifest))
                with self.assertRaises(ValueError):
                    notices.verify(self.write_apk([(entry, original)]), self.assets, None)
        for invalid in (b"", original[:19], original[:18] + b"\x3e\x00" + original[20:],
                        original[:52] + bytes(2) + original[54:]):
            with self.subTest(size=len(invalid), machine=invalid[18:20]):
                # Matching content identities are not ABI evidence.
                manifest["producer_jni"] = {**ident, "bytes": len(invalid), "sha256": notices.sha(invalid)}
                path.write_bytes(notices.json_bytes(manifest))
                with self.assertRaises(ValueError):
                    notices.verify(self.write_apk([(entry, invalid)]), self.assets, None)
                manifest["producer_jni"] = ident
                path.write_bytes(notices.json_bytes(manifest))
                self.jni.write_bytes(invalid)
                with self.assertRaises(ValueError):
                    notices.verify(self.write_apk([(entry, invalid)]), self.assets, self.jni)

    def test_selected_32_bit_elf_and_recipe(self):
        path = self.stage()
        manifest = json.loads(path.read_bytes())
        selected = "armeabi-v7a"
        manifest["recipe"] = notices.build_recipe(selected, "debug")
        header = bytearray(self.jni.read_bytes()[:52])
        header[4] = 1
        header[18:20] = (40).to_bytes(2, "little")
        header[40:42] = (52).to_bytes(2, "little")
        entry = f"lib/{selected}/{notices.LIBRARY}"
        for elf_class in (1, 2):
            header[4] = elf_class
            body = bytes(header)
            manifest["producer_jni"] = {"filename": notices.LIBRARY, "bytes": len(body), "sha256": notices.sha(body)}
            path.write_bytes(notices.json_bytes(manifest))
            apk = self.write_apk([(entry, body)])
            if elf_class == 1:
                notices.verify(apk, self.assets, None)
            else:
                with self.assertRaisesRegex(ValueError, "ELF"):
                    notices.verify(apk, self.assets, None)

    def test_bridge_must_be_unique_across_abi_directories(self):
        self.stage()
        entry = (f"lib/arm64-v8a/{notices.LIBRARY}", self.jni.read_bytes())
        other = (f"lib/x86_64/{notices.LIBRARY}", b"wrong ABI")
        for members in ([], [other], [entry, other], [entry, entry]):
            with self.subTest(names=[k for k, _ in members]):
                if members == [entry, entry]:
                    with self.assertWarnsRegex(UserWarning, "Duplicate name"):
                        apk = self.write_apk(members)
                else:
                    apk = self.write_apk(members)
                with self.assertRaisesRegex(ValueError, "exactly one packaged"):
                    notices.verify(apk, self.assets, None)

    def test_streamed_notices_validate_original_digest_and_last_byte(self):
        path = self.stage()
        manifest = json.loads(path.read_bytes())
        row = next(package for package in manifest["packages"] if package["name"] == notices.PACKAGE)["files"][0]
        loose = path.parent / row["path"]
        entry = (f"lib/arm64-v8a/{notices.LIBRARY}", self.jni.read_bytes())
        for data in (b"", b"n" * (2 * notices._VERIFY_CHUNK) + b"Z"):
            # Streaming fixture deliberately substitutes an exact new content
            # identity, never an inconsistent SHA-addressed path.
            self.assertEqual(sum(item["path"] == row["path"] for package in manifest["packages"]
                                 for item in package["files"]), 1)
            loose.unlink()
            digest = notices.sha(data)
            row.update(bytes=len(data), sha256=digest, path=f"share/dependency-notices/sha256/{digest}")
            loose = path.parent / row["path"]
            loose.write_bytes(data)
            path.write_bytes(notices.json_bytes(manifest))
            apk = self.write_apk([entry])
            with patch.object(zipfile.ZipFile, "read", side_effect=AssertionError("whole-member read")):
                notices.verify(apk, self.assets, None)
        loose.write_bytes(data[:-1] + b"Y")
        with self.assertRaisesRegex(ValueError, "APK Rust notice"):
            notices.verify(apk, self.assets, None)
        # Loose and APK now agree with each other, but NOT with the listed hash.
        with self.assertRaisesRegex(ValueError, "SHA-256 differs"):
            notices.verify(self.write_apk([entry]), self.assets, None)

    def test_v2_rejects_missing_or_orphan_objects_and_tampered_original_mapping(self):
        path = self.stage()
        original = path.read_bytes()
        manifest = json.loads(original)
        package_index = next(i for i, package in enumerate(manifest["packages"]) if package["name"] == "fixture-macro")
        row = manifest["packages"][package_index]["files"][0]
        loose = path.parent / row["path"]
        data = loose.read_bytes()
        jni = (f"lib/arm64-v8a/{notices.LIBRARY}", self.jni.read_bytes())
        apk = self.write_apk([jni])
        for change in (
            {"original_path": "../LICENSE"},
            {"original_filename": "other"},
            {"original_filename": "../LICENSE"},
            {"path": "share/dependency-notices/sha256/" + "0" * 64},
            {"bytes": len(data)+1},
        ):
            tampered = json.loads(original)
            tampered["packages"][package_index]["files"][0].update(change)
            path.write_bytes(notices.json_bytes(tampered))
            with self.subTest(change=change), self.assertRaises(ValueError):
                notices.verify(self.write_apk([jni]), self.assets, self.jni)
        path.write_bytes(original)
        apk = self.write_apk([jni])
        loose.unlink()
        with self.assertRaisesRegex(ValueError, "missing staged Rust notice"):
            notices.verify(apk, self.assets, self.jni)
        loose.write_bytes(data)
        orphan = loose.with_name("0" * 64)
        orphan.write_bytes(b"unattributed object")
        with self.assertRaisesRegex(ValueError, "Unindexed"):
            notices.verify(apk, self.assets, self.jni)
        orphan.unlink()
        notices.verify(apk, self.assets, self.jni)
        # No repeated physical ZIP object, even if duplicate bytes are
        # identical. Multiple attributions exist only in the manifest.
        member = "assets/legal/rust-jni/" + row["path"]
        with zipfile.ZipFile(apk,"a") as archive:
            import warnings
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", UserWarning)
                archive.writestr(member,data)
        with self.assertRaisesRegex(ValueError, "entries differ"):
            notices.verify(apk, self.assets, self.jni)
        # Missing physical object in APK while staged object remains intact.
        apk = self.scratch / "missing-object.apk"
        with zipfile.ZipFile(apk,"w") as archive:
            archive.writestr(*jni)
            for source in (self.assets / notices.SUBTREE).rglob("*"):
                if source.is_file() and source != loose:
                    archive.write(source,"assets/" + source.relative_to(self.assets).as_posix())
        with self.assertRaisesRegex(ValueError, "entries differ"):
            notices.verify(apk, self.assets, self.jni)

    def test_damaged_zip_member_crc_is_not_accepted(self):
        self.stage()
        entry = f"lib/arm64-v8a/{notices.LIBRARY}"
        apk = self.write_apk([(entry, self.jni.read_bytes())], compression=zipfile.ZIP_STORED)
        with zipfile.ZipFile(apk) as z:
            item = z.getinfo(entry)
        with apk.open("r+b") as raw:
            raw.seek(item.header_offset + 26)
            name_len = int.from_bytes(raw.read(2), "little")
            extra_len = int.from_bytes(raw.read(2), "little")
            raw.seek(name_len + extra_len + item.file_size - 1, 1)
            last = raw.read(1)
            raw.seek(-1, 1)
            raw.write(bytes([last[0] ^ 1]))
        with self.assertRaises(zipfile.BadZipFile):
            notices.verify(apk, self.assets, None)


if __name__ == "__main__":
    unittest.main()
