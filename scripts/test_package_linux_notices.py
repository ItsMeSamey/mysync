import io
from pathlib import Path
import runpy
import tarfile
import tempfile
from types import SimpleNamespace
import unittest

tool = runpy.run_path(str(Path(__file__).with_name("package-linux.py")))


class LinuxNoticeTest(unittest.TestCase):
    def test_bundled_attribution_cannot_replace_the_package_license(self):
        with tempfile.TemporaryDirectory() as work:
            registry = Path(work) / "registry"
            member = "example-1.0.0"
            directory = registry / "src/index" / member
            directory.mkdir(parents=True)
            manifest = directory / "Cargo.toml"
            manifest.write_text('[package]\nname = "example"\nversion = "1.0.0"\n')
            cache = registry / "cache/index"
            cache.mkdir(parents=True)
            archive = cache / (member + ".crate")
            package = {"id": "placeholder", "name": "example", "version": "1.0.0",
                       "manifest_path": str(manifest)}
            collector = SimpleNamespace(
                locked_registry_notices=lambda *_: (set(), {}),
                declared_license_supplement=lambda *_: (set(), {}),
            )
            published = {
                "Cargo.toml": manifest.read_bytes(),
                "NOTICE": b"Package attribution.",
                "vendor/LICENSE": b"An imported component's own license.",
            }

            def extract_notices():
                with tarfile.open(archive, "w:gz") as crate:
                    for name, data in published.items():
                        entry = tarfile.TarInfo(f"{member}/{name}")
                        entry.size = len(data)
                        crate.addfile(entry, io.BytesIO(data))
                return tool["registry_notices"](package, tool["sha"](archive.read_bytes()), collector)

            with self.assertRaisesRegex(ValueError, "No package license file"):
                extract_notices()
            published["LICENSE"] = b" \n"
            with self.assertRaisesRegex(ValueError, "Blank file"):
                extract_notices()
            published["LICENSE"] = b"The package's own license."
            self.assertEqual(extract_notices(), {key: value for key, value in published.items() if key != "Cargo.toml"})


if __name__ == "__main__":
    unittest.main()
