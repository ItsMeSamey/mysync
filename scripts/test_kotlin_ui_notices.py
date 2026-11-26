"""The distribution must retain exact upstream attribution, including nested notices."""

import hashlib
import json
from pathlib import Path
import tempfile
import unittest
import zipfile

from check_kotlin_ui import verify_archive, verify_source


class KotlinUiNoticesTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "native-ui"
        self.root.mkdir()
        self.files = {"LICENSE.txt": b"original license", "ORIGIN.json": b"{}",
                      "src/main/resource-provenance/icons/LICENSE.txt": b"component license",
                      "src/main/kotlin/Control.kt": b"class Control"}
        for name, data in self.files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        metadata = {"files": [{"path": name, "bytes": len(data),
                               "sha256": hashlib.sha256(data).hexdigest()}
                              for name, data in self.files.items()]}
        (self.root / "UPSTREAM.json").write_text(json.dumps(metadata))

    def package(self, notices):
        archive = Path(self.temp.name) / "app.apk"
        with zipfile.ZipFile(archive, "w") as package:
            for name, data in notices.items():
                package.writestr("assets/third_party/kotlin-ui/" + name, data)
        return archive

    def test_accepts_exact_source_and_nested_packaged_notices(self):
        notices = verify_source(self.root)
        self.assertEqual(4, verify_archive(self.package(notices), notices))

    def test_rejects_changed_imported_source(self):
        (self.root / "src/main/kotlin/Control.kt").write_text("class Changed")
        with self.assertRaisesRegex(ValueError, "differs from its recorded revision"):
            verify_source(self.root)

    def test_rejects_missing_component_notice_from_package(self):
        notices = verify_source(self.root)
        incomplete = {name: data for name, data in notices.items() if not name.startswith("src/")}
        with self.assertRaisesRegex(ValueError, "exact Kotlin-UI notice set"):
            verify_archive(self.package(incomplete), notices)

    def test_rejects_replaced_license_even_with_same_size(self):
        notices = verify_source(self.root)
        changed = dict(notices, **{"LICENSE.txt": b"X" * len(notices["LICENSE.txt"])})
        with self.assertRaisesRegex(ValueError, "notice differs from source"):
            verify_archive(self.package(changed), notices)

    def test_rejects_unrecorded_source(self):
        (self.root / "untracked.kt").write_text("class Unrecorded")
        with self.assertRaisesRegex(ValueError, "Unrecorded Kotlin-UI source"):
            verify_source(self.root)


if __name__ == "__main__":
    unittest.main()
