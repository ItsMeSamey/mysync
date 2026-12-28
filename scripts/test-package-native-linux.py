"""Host-only synthetic packaging contract tests; no builds or services."""
from __future__ import annotations

import importlib.util
import copy
import gzip
import json
from pathlib import Path
import stat
import tarfile
import tempfile
import unittest
from unittest.mock import patch

path = Path(__file__).with_name("package-native-linux.py")
spec = importlib.util.spec_from_file_location("native_packaging", path)
native = importlib.util.module_from_spec(spec)
spec.loader.exec_module(native)


class FakeCollector:
    @staticmethod
    def dependency_enabled(package, node, dependency, resolved):
        return dependency["enabled"]


class NativePackageTests(unittest.TestCase):
    def test_physical_and_relative_input_fence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "license").write_text("synthetic")
            self.assertEqual(native.relative_pin(root, "license"), root / "license")
            for name in ("../license", "/license", "./license", "sub//license", "sub\\license"):
                with self.subTest(name=name), self.assertRaises((ValueError, OSError)):
                    native.relative_pin(root, name)
            (root / "link").symlink_to(root / "license")
            with self.assertRaises(ValueError):
                native.relative_pin(root, "link")

    def test_archive_canonical_and_no_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            payload = root / "payload"
            (payload / "usr/bin").mkdir(parents=True)
            binary = payload / "usr/bin/centeral-qt"
            binary.write_bytes(b"synthetic")
            binary.chmod(0o755)
            archive = root / "one.tar.gz"
            native.make_payload_archive(payload, archive)
            two = root / "two.tar.gz"
            native.make_payload_archive(payload, two)
            self.assertEqual(native.sha(archive), native.sha(two))
            with tarfile.open(archive) as stream:
                members = stream.getmembers()
                self.assertEqual([m.name for m in members],
                                 ["payload", "payload/usr", "payload/usr/bin", "payload/usr/bin/centeral-qt"])
                self.assertTrue(all((m.uid, m.gid, m.mtime) == (0, 0, 0) for m in members))
                self.assertEqual(stat.S_IMODE(members[-1].mode), 0o755)
                self.assertEqual(stream.extractfile(members[-1]).read(), b"synthetic")
            (payload / "bad").symlink_to(binary)
            with self.assertRaises(ValueError):
                native.make_payload_archive(payload, root / "bad.tar.gz")

    def test_resume_service_payload_exact_members_and_pins(self):
        collector = native.load_collector()
        expected = {
            "usr/lib/systemd/user/centeral-provider.service":
                ("packaging/centeral-provider.service", "unit_sha256", 0o644),
            "usr/lib/systemd/user/centeral-wake.service":
                ("packaging/linux/centeral-wake.service", "wake_unit_sha256", 0o644),
            "usr/lib/centeral/wake":
                ("packaging/linux/centeral-wake", "wake_script_sha256", 0o755),
        }
        receipt = {pin: native.sha(native.ROOT / source)
                   for source, pin, mode in expected.values()}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            payload = root / "payload"
            native.stage_service_payload(collector, payload, receipt)
            files = {p.relative_to(payload).as_posix() for p in payload.rglob("*")
                     if p.is_file()}
            self.assertEqual(files, set(expected))
            for destination, (source, pin, mode) in expected.items():
                path = payload / destination
                self.assertEqual(native.sha(path), receipt[pin])
                self.assertEqual(stat.S_IMODE(path.lstat().st_mode), mode)
                self.assertEqual(path.read_bytes(), (native.ROOT / source).read_bytes())
            self.assertIn("ExecStart=/usr/lib/centeral/wake",
                          (payload / "usr/lib/systemd/user/centeral-wake.service").read_text())
            for index, altered in enumerate(receipt):
                with self.subTest(pin=altered), self.assertRaisesRegex(ValueError, "digest changed"):
                    native.stage_service_payload(collector, root / f"bad{index}",
                                                 {**receipt, altered: "0" * 64})
            self.assertEqual(native.FORMAT, "centeral.native-desktop-prebuilt.v2")

    def test_dependency_notice_relocation_preserves_index_prefix(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            notices = root / "notices"
            rel = "share/dependency-notices/fixture/00-LICENSE"
            source = notices / rel
            source.parent.mkdir(parents=True)
            source.write_text("synthetic dependency notice")
            digest = native.sha(source)
            index = [{"name":"fixture","files":[{"path":rel,"sha256":digest}]}]
            (notices / "share/dependency-notices.json").write_text(json.dumps(index))
            licenses = root / "payload/usr/share/licenses/centeral"
            native.relocate_notices(notices, licenses)
            self.assertFalse(notices.exists())
            restored = json.loads((licenses / "share/dependency-notices.json").read_text())
            self.assertEqual(restored, index)
            self.assertEqual(native.sha(licenses / restored[0]["files"][0]["path"]), digest)

    def test_shared_ui_receipt_and_exact_source_pin(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            ui = root / "shared"
            ui.mkdir()
            pin = root / "shared-ui.pin"
            commit, tree = "1" * 40, "2" * 40
            rows = ["commit=" + commit, "tree=" + tree, "archive_sha256=" + "3" * 64,
                    "component=qt/applications/central", "license_root=LICENSE.txt",
                    "license_derived=qt/include/smallthingz/LICENSE-myted",
                    "license_theme=qt/licenses/MyVid-MIT.txt"]
            for relative in sorted(native.UI_SELECTED_PATHS):
                f = ui / relative
                f.parent.mkdir(parents=True, exist_ok=True)
                f.write_text("synthetic " + relative)
                rows.append("file." + relative + "=" + native.sha(f))
            pin.write_text("\n".join(rows) + "\n")
            receipt = {"commit": commit, "tree": tree}
            native.verify_ui_selection(pin, ui, receipt)
            for wrong in ({"commit": "4" * 40, "tree": tree},
                          {"commit": commit, "tree": "4" * 40}):
                with self.assertRaisesRegex(ValueError, "pinned shared UI commit/tree"):
                    native.verify_ui_selection(pin, ui, wrong)
            (ui / "qt/applications/central/include/smallthingz/central/panel.hpp").write_text("changed")
            with self.assertRaisesRegex(ValueError, "digest changed"):
                native.verify_ui_selection(pin, ui, receipt)

    def test_generated_recipe_leaves_ownership_to_fakeroot(self):
        import shlex
        template = (native.SOURCE / "native-desktop.PKGBUILD.in").read_text()
        self.assertEqual(template.count("@PAYLOAD_SHA256@"), 1)
        self.assertEqual(template.count("@PKGREL@"), 1)
        recipe = template.replace("@PAYLOAD_SHA256@", "a" * 64).replace("@PKGREL@", "1")
        body = recipe.split("package() {\n", 1)[1].split("\n}", 1)[0]
        commands = [shlex.split(line) for line in body.splitlines()
                    if line.strip() and not line.lstrip().startswith("#")]
        self.assertEqual(commands, [["cp", "-a", "--no-preserve=ownership",
                                     "$srcdir/payload/usr", "$pkgdir/"]])
        self.assertIn("sha256sums=('" + "a" * 64 + "')", recipe)
        self.assertIn("pkgrel=1", recipe)
        dependencies = recipe.split("depends=(", 1)[1].split(")", 1)[0]
        self.assertEqual(shlex.split(dependencies), native.RUNTIME_DEPS)

    def test_folder_helper_owned_by_desktop_and_provider_remains_runtime(self):
        expected = {"centeral-folders", "centeral-qt", "centeral-account", "centeral-passwords"}
        self.assertEqual(set(native.BINARIES), expected)
        qualified = {name: {"sha256": "a" * 64, "bytes": 128} for name in expected}
        native.exact_keys(qualified, set(native.BINARIES), "binary set")
        with self.assertRaises(ValueError):
            native.exact_keys({**qualified, "centeral-provider": {}}, set(native.BINARIES), "binary set")
        with self.assertRaises(ValueError):
            native.exact_keys({name: row for name, row in qualified.items() if name != "centeral-folders"},
                              set(native.BINARIES), "binary set")
        template = (native.SOURCE / "native-desktop.PKGBUILD.in").read_text()
        self.assertIn("'smallthingz.central-runtime>=0.1.0-2'", template)
        self.assertIn("smallthingz.central-runtime>=0.1.0-2", native.RUNTIME_DEPS)
        for field in ("conflicts", "replaces"):
            value = template.split(field + "=(", 1)[1].split(")", 1)[0]
            self.assertNotIn("smallthingz.central-runtime", value)

    def test_retained_binary_provenance_and_exact_mtree(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "desc").write_text("%NAME%\nsmallthingz.centeral\n\n%VERSION%\n0.1.0-3\n")
            entries = ["./usr/bin/" + n + " size=128 sha256digest=" + "a" * 64
                       for n in native.BINARIES if n != "centeral-folders"]
            (root / "mtree").write_bytes(gzip.compress(("\n".join(entries) + "\n").encode()))
            pin = {"name": native.PACKAGE, "version": "0.1.0-3",
                   "desc_sha256": native.sha(root / "desc"), "mtree_sha256": native.sha(root / "mtree")}
            receipt = {"format": native.RETAINED_FORMAT, "source_commit": "1" * 40,
                       "source_tree": "2" * 40, "retained_package": pin,
                       "binaries": {}}
            for name in native.BINARIES:
                provenance = ({"kind": "compiled", "source_commit": "1" * 40, "source_tree": "2" * 40}
                              if name == "centeral-folders" else
                              {"kind": "retained_installed", "source_commit": None,
                               "package": native.PACKAGE, "version": "0.1.0-3"})
                receipt["binaries"][name] = {"sha256": "a" * 64, "bytes": 128, "provenance": provenance}
            native.binary_identities(receipt, root)
            with self.assertRaises(ValueError):
                native.binary_identities(receipt, None)
            for name, key, value in (("centeral-qt", "sha256", "b" * 64),
                                     ("centeral-account", "bytes", 129)):
                altered = copy.deepcopy(receipt); altered["binaries"][name][key] = value
                with self.assertRaisesRegex(ValueError, "MTREE"):
                    native.binary_identities(altered, root)
            altered = copy.deepcopy(receipt)
            altered["binaries"]["centeral-qt"]["provenance"]["source_commit"] = "1" * 40
            with self.assertRaisesRegex(ValueError, "not be attributed"):
                native.binary_identities(altered, root)
            altered = copy.deepcopy(receipt)
            altered["binaries"]["centeral-folders"]["provenance"]["source_tree"] = "3" * 40
            with self.assertRaisesRegex(ValueError, "source mismatch"):
                native.binary_identities(altered, root)
            (root / "desc").write_text("changed")
            with self.assertRaisesRegex(ValueError, "digest changed"):
                native.binary_identities(receipt, root)

    def test_selected_graph_exact_features_and_ignores_inactive_legacy(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve() / "src"
            vendor = root.parent / "vendor"
            root.mkdir()
            vendor.mkdir()
            for location in (root, vendor):
                (location / "Cargo.toml").write_text("synthetic")
            p = {"id":"p", "name":"centeral", "version":"0.1.0", "source":None,
                 "manifest_path":str(root / "Cargo.toml")}
            dep = {"id":"d", "name":"iced", "version":"0.1.0",
                   "source":"registry+https://github.com/rust-lang/crates.io-index",
                   "manifest_path":str(vendor / "Cargo.toml")}
            edge = {"pkg":"d","enabled":False}
            node = {"id":"p", "features":sorted(native.FEATURES), "deps":[edge]}
            metadata = {"workspace_root":str(root), "packages":[p, dep],
                        "resolve":{"root":"p", "nodes":[node, {"id":"d","features":[],"deps":[]}]}}
            with patch.object(native,"ROOT",root):
                selected, fingerprint = native.selected_graph(metadata,vendor,FakeCollector)
                self.assertEqual(selected,[p])
                self.assertIsNotNone(native.HEX.fullmatch(fingerprint))
                edge["enabled"] = True
                with self.assertRaisesRegex(ValueError,"Legacy frontend"):
                    native.selected_graph(metadata,vendor,FakeCollector)
                dep["name"] = "peeroxide"
                metadata["resolve"]["nodes"][1]["features"] = ["owned-relay-fixture"]
                with self.assertRaisesRegex(ValueError,"Dev-only owned relay fixture"):
                    native.selected_graph(metadata,vendor,FakeCollector)
                edge["enabled"] = False
                node["features"].append("desktop")
                with self.assertRaisesRegex(ValueError,"Wrong native desktop"):
                    native.selected_graph(metadata,vendor,FakeCollector)


if __name__ == "__main__":
    unittest.main()
