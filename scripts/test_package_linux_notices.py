import io
from pathlib import Path
import runpy
import shutil
import tarfile
import tempfile
import tomllib
from types import SimpleNamespace
import unittest
from zipfile import ZipFile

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


class ReviewedUIImportTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve() / "build+sync"
        self.root.mkdir()
        checkout = Path(__file__).resolve().parents[1]
        self.vendor = self.root / "vendor"
        shutil.copytree(checkout / "vendor", self.vendor)
        record = Path(tool["UI_SOURCES"])
        (self.root / record.parent).mkdir()
        for rel in (record, Path("Cargo.toml")):
            shutil.copyfile(checkout / rel, self.root / rel)

    def sources(self):
        return tool["ui_sources"](self.root)

    def package(self, name):
        path, version = tool["UI_PACKAGES"][name]
        directory = self.vendor / path
        # Simulate a genuine Cargo file URL in this controlled fixture: the + is
        # literal, not pathlib.as_uri()'s %2B. Production must not author the ID.
        fragment = {"native-ui-panel-layout": version}.get(name, f"{name}@{version}")
        return {"name": name, "version": version, "license": "Apache-2.0", "source": None,
                "manifest_path": str(directory / "Cargo.toml"),
                "id": f"path+file://{directory}#{fragment}"}

    def test_three_packages_get_their_own_verbatim_upstream_notices_in_bundle(self):
        data = self.sources()
        files = {}
        for name in tool["UI_PACKAGES"]:
            package = self.package(name)
            # None has no fallback/GPL collector. A specific grant binding must succeed.
            notice = tool["local_notices"](package, None, data, self.root)
            supplier, names = (
                ("native-ui-components", ("LICENSE", "NOTICE", "LICENSES/GPL-3.0.txt"))
                if name == tool["SCREEN"] else ("native-ui", ("LICENSE-APACHE", "LICENSE-MIT"))
            )
            expected = {"upstream/" + n: (self.vendor / supplier / n).read_bytes() for n in names}
            self.assertEqual(notice, expected)
            files.update({f"notices/{name}/{n}": b for n, b in notice.items()})
        # Exercise ZIP byte transport only; this sentinel is explicitly not a tested program.
        payload = self.root / "bundle-test-input"
        payload.write_bytes(b"notice transport fixture")
        payload.chmod(0o700)
        output = self.root / "fixture.zip"
        tool["bundle"](output, payload, tool["sha"](payload.read_bytes()), files)
        with ZipFile(output) as archive:
            for name, body in files.items():
                self.assertEqual(archive.read(name), body)

    def test_imported_manifests_resolve_to_the_two_actual_suppliers(self):
        def manifest(name):
            p = Path(self.package(name)["manifest_path"])
            return p.parent, tomllib.loads(p.read_text())
        screen, adapter, panel = (tool[k] for k in ("SCREEN", "ADAPTER", "PANEL"))
        s, sm = manifest(screen)
        a, am = manifest(adapter)
        p, pm = manifest(panel)
        self.assertEqual((s / sm["dependencies"][adapter]["path"]).resolve(), a)
        self.assertEqual((a / am["dependencies"][panel]["path"]).resolve(), p)
        self.assertEqual(sm["dependencies"]["iced_core"], am["dependencies"]["iced_core"])
        self.assertNotIn("dependencies", pm)
        envelope = tomllib.loads((self.vendor / "native-ui/Cargo.toml").read_text())["workspace"]
        self.assertEqual(envelope["members"], ["crates/native-ui-panel-layout"])
        self.assertEqual(envelope["package"]["version"], "0.5.1")

    def test_setup_delivery_preserves_the_canonical_manifest_except_for_its_local_toolkit_edge(self):
        origin = self.sources()["native-ui-components"]
        path = "app/centeralsync/linux/Cargo.toml"
        self.assertNotIn(path, origin["files"])
        adaptation = origin["upstream_manifests"][path]
        body = (self.vendor / "native-ui-components" / path).read_bytes()
        self.assertEqual(tool["sha"](body), origin["downstream"][path])
        local = adaptation["replacement"].encode()
        self.assertEqual(body.splitlines().count(local), 1)
        upstream = body.replace(local, adaptation["original"].encode())
        self.assertEqual(tool["sha"](upstream), adaptation["sha256"])
        dep = tomllib.loads(upstream.decode())["dependencies"][adaptation["dependency"]]
        self.assertEqual(dep, {"git": "https://github.com/SmallThingz/native-ui.git",
                               "rev": "62be19ef4e5f7addbd4588a145bfa591b7ee0400", "version": "=0.5.1"})
        # A restored old enrollment or a local edit must never enter Cargo silently.
        body_path = self.vendor / "native-ui-components/app/centeralsync/linux/setup.rs"
        body_path.unlink()
        with self.assertRaisesRegex(ValueError, "Missing UI source"):
            self.sources()

    def test_only_the_exact_sync_mode_package_shares_existing_first_party_notices(self):
        checkout = Path(__file__).resolve().parents[1]
        leaf = Path("crates/centeralsync-mode")
        shutil.copytree(checkout / leaf, self.root / leaf)
        for n in ("LICENSE", "NOTICE", "distribution/first-party-notices.txt"):
            shutil.copyfile(checkout / n, self.root / n)
        policy = runpy.run_path(str(checkout / "scripts/package-sync-notices.py"))
        notices = {policy["NAMESPACE"] + n: b for n, b in policy["approved_notices"](self.root).items()}
        manifest = self.root / leaf / "Cargo.toml"
        declared = tomllib.loads(manifest.read_text())["package"]
        package = {**declared, "manifest_path": str(manifest), "source": None}
        bind = tool["sync_mode_notice_refs"]
        expected = [{"path": p, "sha256": tool["sha"](notices[p])}
                    for p in ("notices/centeralsync/LICENSE", "notices/centeralsync/NOTICE")]
        self.assertEqual(bind(package, self.root, notices), expected)
        for overrides in ({"license": "MIT"}, {"name": "other-mode"}, {"version": "0.1.1"},
                          {"source": tool["CRATES_IO"]}, {"manifest_path": str(self.root / "Cargo.toml")}):
            with self.subTest(overrides=overrides), self.assertRaisesRegex(ValueError, "mode source"):
                bind(dict(package, **overrides), self.root, notices)
        with self.assertRaisesRegex(ValueError, "mode notice"):
            bind(package, self.root, dict(notices, **{"notices/centeralsync/LICENSE": b"not our grant"}))
        (manifest.parent / "build.rs").touch()
        with self.assertRaisesRegex(ValueError, "mode crate"):
            bind(package, self.root, notices)

    def test_explicit_root_member_cannot_override_vendor_exclusions(self):
        manifest = self.root / "Cargo.toml"
        original = manifest.read_text()
        self.sources()
        self.assertEqual(tomllib.loads(original)["package"]["name"], "centeralsync")
        for member in (".", "vendor/native-ui"):
            with self.subTest(member=member):
                manifest.write_text(original.replace("members = [", f'members = ["{member}", ', 1))
                with self.assertRaisesRegex(ValueError, "vendor exclusions"):
                    self.sources()

    def test_changed_source_or_grant_without_version_change_is_rejected(self):
        for path in ("native-ui/LICENSE-APACHE", "native-ui-components/NOTICE",
                     "native-ui-components/app/centeralsync/linux/choice_review.rs",
                     "native-ui-components/app/centeralsync/linux/setup.rs",
                     "native-ui-components/app/centeralsync/linux/create_form.rs",
                     "native-ui-components/app/centeralsync/linux/browse.rs",
                     "native-ui-components/app/centeralsync/linux/desktop_shell.rs",
                     "native-ui-components/app/centeralsync/linux/startup_surface.rs"):
            with self.subTest(path=path):
                p = self.vendor / path
                old = p.read_bytes()
                p.write_bytes(old.replace(old[:1], b"!", 1))
                with self.assertRaisesRegex(ValueError, "Changed UI source"):
                    self.sources()
                p.write_bytes(old)
        (self.vendor / "native-ui-components/LICENSES/GPL-3.0.txt").unlink()
        with self.assertRaisesRegex(ValueError, "Missing UI source"):
            self.sources()

    def test_extra_config_build_script_and_symlink_are_not_imported(self):
        for n in (".cargo", "native-ui/adapters/iced/build.rs", "other-crate"):
            p = self.vendor / n
            p.touch()
            with self.assertRaisesRegex(ValueError, "Unexpected UI source entry"):
                self.sources()
            p.unlink()
        grant = self.vendor / "native-ui-components/LICENSE"
        copy = self.root / "same-license"
        grant.rename(copy)
        grant.symlink_to(copy)
        with self.assertRaisesRegex(ValueError, "Changed UI source"):
            self.sources()

    def test_unknown_or_misplaced_package_cannot_borrow_ui_grant(self):
        data = self.sources()
        package = self.package(tool["SCREEN"])
        bad = [dict(package, name="another-component"),
               dict(package, manifest_path=str(self.root / "Cargo.toml")),
               dict(package, source="git+file:///tmp/native-ui"),
               dict(package, license="GPL-3.0-only")]
        alias = self.root / "alias"
        alias.symlink_to(Path(package["manifest_path"]).parent, target_is_directory=True)
        bad.append(dict(package, manifest_path=str(alias / "Cargo.toml")))
        for item in bad:
            with self.subTest(package=item), self.assertRaisesRegex(ValueError, "UI package"):
                tool["local_notices"](item, None, data, self.root)

    def graph_fixture(self):
        ids = {n: self.package(n)["id"] for n in tool["UI_PACKAGES"]}
        screen, adapter, panel = (ids[tool[k]] for k in ("SCREEN", "ADAPTER", "PANEL"))
        packages = {i: self.package(n) for n, i in ids.items()}
        packages["root"] = {"name": "centeralsync", "manifest_path": str(self.root / "Cargo.toml")}
        cargo = tool["CRATES_IO"]
        graph = {key: {"dependencies": deps} for key, deps in (
            ("root", [screen]), (screen, [cargo + "#iced_core@0.14.0", cargo + "#iced_widget@0.14.2", adapter]),
            (adapter, [cargo + "#iced_core@0.14.0", panel]), (panel, []))}
        return packages, graph, screen, adapter

    def test_cargo_ids_are_opaque_under_literal_plus_checkout(self):
        packages, graph, screen, _ = self.graph_fixture()
        self.assertIn("/build+sync/", screen)
        self.assertIn("%2B", self.root.as_uri())
        tool["ui_graph"](packages, graph, "root", self.root)
        packages[screen]["id"] = screen.replace("+sync", "%2Bsync")
        with self.assertRaisesRegex(ValueError, "Ambiguous UI package"):
            tool["ui_graph"](packages, graph, "root", self.root)
        packages[screen]["id"] = screen
        packages["duplicate"] = dict(packages[screen], id="duplicate")
        with self.assertRaisesRegex(ValueError, "Ambiguous UI package"):
            tool["ui_graph"](packages, graph, "root", self.root)

    def test_no_credit_for_three_disconnected_packages(self):
        packages, graph, screen, adapter = self.graph_fixture()
        tool["ui_graph"](packages, graph, "root", self.root)
        graph[screen]["dependencies"].remove(adapter)
        with self.assertRaisesRegex(ValueError, "dependency chain"):
            tool["ui_graph"](packages, graph, "root", self.root)


if __name__ == "__main__":
    unittest.main()
