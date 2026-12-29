"""Exercise the fixed production verifier against its selected source and notice bytes."""

import hashlib
from pathlib import Path
import runpy
import shutil
import tempfile
import unittest
import warnings
import zipfile

from check_kotlin_ui import verify_archive, verify_source


CONTROLS = "src/main/kotlin/smallthingz/ui/components/NativeControls.kt"
OREO = "src/main/kotlin/smallthingz/ui/text/OreoLineMetrics.kt"
NESTED_LICENSE = "src/main/resource-provenance/reverb-icons/GPL-3.0.txt"


class KotlinUiNoticesTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Never edit the supplier. One independent, symlink-preserving copy of
        # the clean product module per suite; no ignores, links back or mock pin.
        # Verify before touching a copied path (including before following any link).
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name) / "android/native-ui"
        source = Path(__file__).resolve().parents[1] / "android/native-ui"
        shutil.copytree(source, cls.root, symlinks=True)
        cls.notices = verify_source(cls.root)

    def replace(self, name, data):
        path = self.root / name
        self.addCleanup(path.write_bytes, path.read_bytes())
        path.write_bytes(data)

    def package(self, notices):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        archive = Path(temp.name) / "app.apk"
        with zipfile.ZipFile(archive, "w") as package:
            for name, data in notices.items():
                package.writestr("assets/third_party/kotlin-ui/" + name, data)
        return archive

    def test_accepts_exact_source_and_nested_packaged_notices(self):
        notices = verify_source(self.root)
        # Independently pinned inventory of packaged names, lengths and byte
        # hashes, including the consumer UPSTREAM.json and component notices.
        roster = "".join(
            f"{name}\t{len(data)}\t{hashlib.sha256(data).hexdigest()}\n"
            for name, data in sorted(notices.items())
        )
        self.assertEqual("5d84732af27d52690dcfdd5b447d371a3ba2a5d61484fa6f5a1ec3cc17aaed2f",
                         hashlib.sha256(roster.encode()).hexdigest())
        self.assertEqual(34, verify_archive(self.package(notices), notices))

    def test_rejects_changed_imported_source(self):
        self.replace(NESTED_LICENSE, b"X" * len(self.notices[NESTED_LICENSE]))
        with self.assertRaisesRegex(ValueError, "differs from its recorded revision"):
            verify_source(self.root)

    def test_rejects_previous_host_adaptation(self):
        # Simulate reverting the supplier font change with the selection backport intact.
        current = (self.root / CONTROLS).read_bytes()
        self.assertEqual("2b4262a80cf342fe0026e2eded33edd0540d9ba2cd50f4f26556cc2049946a10",
                         hashlib.sha256(current).hexdigest())
        stale = current.replace(b"import smallthingz.ui.text.font.legacyTypeface\n", b"", 1)
        create = b"Typeface.create(Typeface.create(style.fontFamily, Typeface.NORMAL), style.weight, style.italic)"
        stale = stale.replace(
            b"typeface = if (Build.VERSION.SDK_INT >= 28) {\n        " + create +
            b"\n    } else legacyTypeface(style.fontFamily, style.weight, style.italic)",
            b"typeface = " + create, 1)
        self.assertEqual("1bb7bbf28609d0d527116cc395169e1d2fa267283be08509989c341381951562",
                         hashlib.sha256(stale).hexdigest())
        self.replace(CONTROLS, stale)
        with self.assertRaisesRegex(ValueError, "Unexpected consumer adaptation: .*NativeControls"):
            verify_source(self.root)

    def test_requires_supplier_local_addition(self):
        path = self.root / OREO
        self.addCleanup(path.write_bytes, path.read_bytes())
        path.unlink()
        with self.assertRaisesRegex(ValueError, "Missing regular Kotlin-UI source: .*OreoLineMetrics"):
            verify_source(self.root)

    def test_rejects_equivalent_but_unpinned_inventory(self):
        self.replace("UPSTREAM.json", self.notices["UPSTREAM.json"] + b"\n")
        with self.assertRaisesRegex(ValueError, "Unexpected Kotlin-UI consumer inventory"):
            verify_source(self.root)

    def test_rejects_missing_component_notice_from_package(self):
        incomplete = self.notices.copy()
        del incomplete[NESTED_LICENSE]
        with self.assertRaisesRegex(ValueError, "exact Kotlin-UI notice set"):
            verify_archive(self.package(incomplete), self.notices)

    def test_rejects_duplicate_archive_entry(self):
        archive = self.package(self.notices)
        with zipfile.ZipFile(archive, "a") as package, warnings.catch_warnings():
            warnings.filterwarnings("ignore", message="Duplicate name:", category=UserWarning)
            package.writestr("assets/third_party/kotlin-ui/LICENSE.txt", self.notices["LICENSE.txt"])
        with self.assertRaisesRegex(ValueError, "exact Kotlin-UI notice set"):
            verify_archive(archive, self.notices)

    def test_rejects_replaced_license_even_with_same_size(self):
        changed = dict(self.notices, **{"LICENSE.txt": b"X" * len(self.notices["LICENSE.txt"])})
        with self.assertRaisesRegex(ValueError, "notice differs from source"):
            verify_archive(self.package(changed), self.notices)

    def test_rejects_unrecorded_source(self):
        path = self.root / "untracked.kt"
        self.assertFalse(path.exists())
        self.addCleanup(path.unlink, missing_ok=True)
        path.write_bytes(b"class Unrecorded")
        with self.assertRaisesRegex(ValueError, "Unrecorded Kotlin-UI source"):
            verify_source(self.root)

    def test_rejects_byte_identical_symlink(self):
        path = self.root / "LICENSE.txt"
        saved = self.root.parent / "saved-license"
        path.rename(saved)
        self.addCleanup(saved.replace, path)
        path.symlink_to(saved)
        with self.assertRaisesRegex(ValueError, "Symlink in Kotlin-UI source: LICENSE.txt"):
            verify_source(self.root)


    def test_main_apk_requires_packaged_reverb_icons_license_after_assembly(self):
        # Reuse the one verified private module copy; never write in the checkout.
        project = self.root.parents[1]
        original = Path(__file__).resolve().parents[1]

        def stage(name):
            dest = project / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(original / name, dest)
            return dest

        for script in ("build-debug.py", "scripts/check_kotlin_ui.py", "distribution_notices.py"):
            stage(script)
        validate = runpy.run_path(str(project / "build-debug.py"))["validate_android_apk"]

        generated = self.root / "build/generated/nativeForeground/res/values/native_amoled_foreground.xml"
        self.assertFalse((self.root / "build").exists())
        self.addCleanup(shutil.rmtree, self.root / "build")
        generated.parent.mkdir(parents=True)
        generated.write_bytes(b"<resources/>")
        with self.assertRaisesRegex(ValueError, "Unrecorded Kotlin-UI source: build/generated/"):
            verify_source(self.root)

        prefix = "assets/third_party/kotlin-ui/"
        entries = {prefix + name: data for name, data in self.notices.items()}
        for name in ("LICENSE", "NOTICE"):
            entries["assets/notices/centeral/" + name] = stage(name).read_bytes()
        for name in ("NOTICE.txt", "endpoint_dns/THIRD_PARTY_NOTICES",
                     "material_icons/LICENSE.txt", "material_icons/NOTICE.txt"):
            entries["assets/third_party/" + name] = stage("android/app/src/main/assets/third_party/" + name).read_bytes()
        entries["assets/third_party/peeroxide/THIRD_PARTY_NOTICES"] = stage("crates/peeroxide/THIRD_PARTY_NOTICES").read_bytes()
        abi = "arm64-v8a"
        entries[f"lib/{abi}/libcenteral_android_bridge.so"] = b"fixture: name check only"

        omitted = prefix + NESTED_LICENSE
        altered = b"!" + entries[omitted][1:]
        self.assertNotEqual(altered, entries[omitted])
        inv = prefix + "UPSTREAM.json"
        forged = entries[inv].replace(hashlib.sha256(entries[omitted]).hexdigest().encode(),
                                      hashlib.sha256(altered).hexdigest().encode())
        self.assertNotEqual(forged, entries[inv])
        archive = project / "android/app/build/outputs/apk/debug/app-debug.apk"
        archive.parent.mkdir(parents=True)
        for changes, error in (
            ({}, None),
            ({omitted: None}, "exact Kotlin-UI notice set"),
            ({omitted: altered}, "Packaged Kotlin-UI notice differs from source:"),
            ({omitted: altered, inv: forged}, "Unexpected Kotlin-UI consumer inventory"),
        ):
            with self.subTest(error=error):
                with zipfile.ZipFile(archive, "w") as package:
                    for name, data in entries.items():
                        value = changes.get(name, data)
                        if value is not None:
                            package.writestr(zipfile.ZipInfo(name), value)
                if error is None:
                    validate(archive, abi)
                else:
                    with self.assertRaisesRegex(SystemExit, "Android APK notice verification failed: .*" + error):
                        validate(archive, abi)
        self.assertEqual(b"<resources/>", generated.read_bytes())


if __name__ == "__main__":
    unittest.main()
