from io import BytesIO
import json
from pathlib import Path
import tempfile
import unittest
import warnings
from zipfile import ZipFile

import check_android_runtime_notices as notices


def jar(entries):
    sink = BytesIO()
    with ZipFile(sink, "w") as archive:
        for path, content in entries.items():
            archive.writestr(path, content)
    return sink.getvalue()


class AndroidRuntimeNoticesTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.catalog = self.root / "catalog.json"
        self.coordinate = "test.example:module:1.0"
        self.application = "test.example.app"
        self.artifact = self.root / "module-1.0.aar"

    def collect(self, catalog):
        self.catalog.write_text(json.dumps(catalog))
        return notices.collect(self.catalog, [(self.coordinate, self.artifact)], "debug", self.application)

    def test_nested_aar_preserves_all_distinct_notice_bytes_and_paths(self):
        self.artifact.write_bytes(jar({
            "META-INF/LICENSE": b"Top-level license",
            "classes.jar": jar({"META-INF/NOTICE": b"Nested attribution"}),
            "libs/part.jar": jar({"vendor/license/LICENSE.md": b"Nested component license"}),
        }))
        files = self.collect({"format": 1, "artifacts": {}, "texts": {}})
        manifest = json.loads(files["manifest.json"])
        item, = manifest["artifacts"]
        self.assertEqual(item["coordinate"], self.coordinate)
        self.assertEqual(item["artifact_sha256"], notices.digest(self.artifact.read_bytes()))
        self.assertEqual(
            {row["source"]["archive_entry"]: files[row["path"]] for row in item["notices"]},
            {"META-INF/LICENSE": b"Top-level license", "classes.jar!META-INF/NOTICE": b"Nested attribution",
             "libs/part.jar!vendor/license/LICENSE.md": b"Nested component license"},
        )

    def test_exact_duplicate_occurrence_keeps_one_artifact_and_rejects_conflicts(self):
        self.artifact.write_bytes(jar({"META-INF/LICENSE": b"Original license"}))
        self.catalog.write_text(json.dumps({"format": 1, "artifacts": {}, "texts": {}}))
        same = (self.coordinate, self.artifact)
        files = notices.collect(self.catalog, [same, same], "debug", self.application)
        self.assertEqual(files, notices.collect(self.catalog, [same], "debug", self.application))

        conflicting = self.root / "conflict" / self.artifact.name
        conflicting.parent.mkdir()
        conflicting.write_bytes(jar({"META-INF/LICENSE": b"Different license"}))
        with self.assertRaisesRegex(ValueError, "duplicate resolved runtime artifact"):
            notices.collect(self.catalog, [same, same, (self.coordinate, conflicting)], "debug", self.application)

    def test_missing_or_stale_version_supplement_fails(self):
        data = jar({"classes.jar": jar({"META-INF/NOTICE": b"Attribution alone"})})
        self.artifact.write_bytes(data)
        catalog = {"format": 1, "artifacts": {}, "texts": {}}
        with self.assertRaisesRegex(ValueError, "lack license text"):
            self.collect(catalog)
        license_path = self.root / "LICENSE.txt"
        license_path.write_bytes(b"Exact upstream license")
        catalog["texts"]["primary"] = {
            "path": "LICENSE.txt", "sha256": notices.digest(license_path.read_bytes()),
            "url": "https://example.org/pinned/LICENSE.txt",
        }
        catalog["artifacts"][self.coordinate] = {self.artifact.name: {
            "sha256": notices.digest(data), "files": ["primary"],
            "evidence": [{"url": "https://example.org/published.pom", "sha256": "a" * 64}],
        }}
        self.assertIn(license_path.read_bytes(), self.collect(catalog).values())
        self.artifact.write_bytes(jar({"classes.jar": jar({"META-INF/NOTICE": b"Modified artifact"})}))
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            self.collect(catalog)

    def client_archive(self, embedded=b"Exact own MIT", extra=None, outer=None):
        license = self.root / "source-license"
        license.write_bytes(b"Exact own MIT")
        entries = {"com/smallthingz/mysync/client/Client.class": b"synthetic class",
                   notices.FIRST_PARTY_LICENSE: embedded, "META-INF/NOTICE": b"Required attribution"}
        entries.update(extra or {})
        self.artifact.write_bytes(jar({"classes.jar": jar(entries), **(outer or {})}))
        self.catalog.write_text(json.dumps({"format": 1, "artifacts": {}, "texts": {}}))
        return (self.artifact, notices.digest(self.artifact.read_bytes()), license)

    def test_exact_first_party_client_preserves_embedded_license_and_other_notice(self):
        client = self.client_archive()
        files = notices.collect(self.catalog, [(notices.FIRST_PARTY_CLIENT, self.artifact)],
                                "release", self.application, client)
        item, = json.loads(files["manifest.json"])["artifacts"]
        self.assertEqual(item["artifact_sha256"], client[1])
        self.assertEqual({row["source"]["archive_entry"]: files[row["path"]] for row in item["notices"]},
                         {"classes.jar!META-INF/NOTICE": b"Required attribution",
                          "classes.jar!META-INF/MYSYNC-LICENSE": b"Exact own MIT"})

    def test_first_party_client_does_not_weaken_third_party_notice_gate(self):
        client = self.client_archive()
        dep = self.root / "module-2.0.jar"
        dep.write_bytes(jar({"META-INF/LICENSE": b"External dependency license"}))
        artifacts = [(notices.FIRST_PARTY_CLIENT, self.artifact), (self.coordinate, dep)]
        files = notices.collect(self.catalog, artifacts, "release", self.application, client)
        self.assertIn(b"External dependency license", files.values())
        dep.write_bytes(jar({"Foreign.class": b"No license"}))
        with self.assertRaisesRegex(ValueError, "lack license text"):
            notices.collect(self.catalog, artifacts, "release", self.application, client)

    def test_first_party_coordinate_requires_exact_qualified_path_sha_and_presence(self):
        client = self.client_archive()
        artifact = [(notices.FIRST_PARTY_CLIENT, self.artifact)]
        for qualification in (None, (self.artifact, "0" * 64, client[2]),
                              (self.root / "another.aar", client[1], client[2])):
            with self.subTest(qualification=qualification):
                with self.assertRaisesRegex(ValueError, "Unqualified MySync client AAR"):
                    notices.collect(self.catalog, artifact, "release", self.application, qualification)
        with self.assertRaisesRegex(ValueError, "not in the resolved runtime"):
            notices.collect(self.catalog, [], "release", self.application, client)

    def test_first_party_rejects_wrong_license_and_foreign_code_even_with_matching_digest(self):
        for changes in ({"embedded": b"Different license"},
                        {"extra": {"foreign/Outside.class": b"foreign"}},
                        {"outer": {"jni/arm64-v8a/libfoo.so": b"foreign"}},
                        {"outer": {"libs/foreign.jar": jar({"LICENSE": b"foreign"})}}):
            with self.subTest(changes=changes):
                client = self.client_archive(**changes)
                with self.assertRaisesRegex(ValueError, "MySync client AAR"):
                    notices.collect(self.catalog, [(notices.FIRST_PARTY_CLIENT, self.artifact)],
                                    "release", self.application, client)

    def test_verifier_checks_exact_namespace_and_leaves_other_notices_alone(self):
        self.artifact.write_bytes(jar({"META-INF/LICENSE": b"Artifact license"}))
        files = self.collect({"format": 1, "artifacts": {}, "texts": {}})
        assets = self.root / "assets"
        notices.stage(assets, files)
        apk = self.root / "app.apk"
        entries = [(notices.APK_PREFIX + name, data) for name, data in files.items()]
        unrelated = [("assets/legal/rust-jni/manifest.json", b"Independent"), ("assets/notices/centeral/LICENSE", b"GPL")]
        with warnings.catch_warnings():
            warnings.filterwarnings("ignore", message="Duplicate name:")
            for name, rows in [
                ("valid", entries),
                ("missing", entries[1:]),
                ("duplicate", entries + [entries[0]]),
                ("wrong bytes", [(entries[0][0], b"changed")] + entries[1:]),
                ("extra", entries + [(notices.APK_PREFIX + "extra.txt", b"extra")]),
            ]:
                with self.subTest(name):
                    with ZipFile(apk, "w") as archive:
                        for path, data in rows + unrelated:
                            archive.writestr(path, data)
                    if name == "valid":
                        self.assertEqual(notices.verify_apk(apk, assets), (1, 1))
                    else:
                        with self.assertRaisesRegex(ValueError, "APK Android runtime notice"):
                            notices.verify_apk(apk, assets)


if __name__ == "__main__":
    unittest.main()
