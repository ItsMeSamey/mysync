import runpy
from pathlib import Path
import tempfile
import unittest
import warnings
from zipfile import ZipFile

tool = runpy.run_path(str(Path(__file__).with_name("package-sync-notices.py")))
PREFIX = "assets/notices/centeralsync/"


class NoticePackagingTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.manifest = self.root / "distribution/first-party-notices.txt"
        self.manifest.parent.mkdir()
        self.expected = {"Example.txt": b"fixture A\r\n", "Second": b"fixture B\n"}
        for name, data in self.expected.items():
            (self.root / name).write_bytes(data)
        self.manifest.write_text("Example.txt\nSecond\n", encoding="utf-8")

    def apk(self, entries):
        path = self.root / "synthetic.apk"
        with ZipFile(path, "w") as archive:
            with warnings.catch_warnings():
                warnings.filterwarnings("ignore", message="Duplicate name:")
                for name, data in entries:
                    archive.writestr(name, data)
        return ZipFile(path)

    def test_final_archive(self):
        files = [(PREFIX + k, v) for k, v in self.expected.items()]
        with self.apk(files + [("assets/other.txt", b"other")]) as archive:
            tool["verify"](archive, PREFIX, self.expected)
        bad = {
            "missing": files[:1],
            "duplicate": files + files[:1],
            "name collision": files + [(files[0][0].upper(), files[0][1])],
            "stale file": files + [(PREFIX + "Retired.txt", b"old")],
            "changed newline": [files[1], (files[0][0], b"fixture A\n")],
        }
        for description, entries in bad.items():
            with self.subTest(description), self.apk(entries) as archive:
                with self.assertRaises(ValueError):
                    tool["verify"](archive, PREFIX, self.expected)

    def test_approval_inputs(self):
        read = tool["approved_notices"]
        self.assertEqual(read(self.root), self.expected)
        self.manifest.unlink()
        with self.assertRaises(FileNotFoundError):
            read(self.root)
        for text in ("", "Example.txt\nexample.TXT", "Missing.txt", "../Example.txt"):
            with self.subTest(text):
                self.manifest.write_text(text, encoding="utf-8")
                with self.assertRaises(ValueError):
                    read(self.root)
        self.manifest.write_text("Second", encoding="utf-8")
        (self.root / "Second").write_bytes(b"")
        with self.assertRaises(ValueError):
            read(self.root)

    def test_desktop_bundle(self):
        for name in ("centeralsync", "centeralsync.exe"):
            with self.subTest(name):
                binary = self.root / name
                binary.write_bytes(b"executable fixture")
                binary.chmod(0o755)
                output = self.root / (name + ".zip")
                tool["package_desktop"](binary, output, self.expected)
                with ZipFile(output) as archive:
                    self.assertEqual(archive.read(name), binary.read_bytes())
                    self.assertCountEqual(archive.namelist(), [name] + [
                        tool["NAMESPACE"] + filename for filename in self.expected
                    ])
                    if archive.getinfo(name).create_system == 3:
                        self.assertTrue(archive.getinfo(name).external_attr >> 16 & 0o111)
                    tool["verify"](archive, tool["NAMESPACE"], self.expected)
                with self.assertRaises(FileExistsError):
                    tool["package_desktop"](binary, output, self.expected)


if __name__ == "__main__":
    unittest.main()
