#!/usr/bin/env python3
"""No-build checks of actual desktop notice output and helper integration."""
from contextlib import redirect_stdout
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
import warnings
import zipfile
from unittest.mock import patch

FAMILY = Path(__file__).resolve().parents[2]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class DistributionNoticeTests(unittest.TestCase):
    def setUp(self):
        fixtures = FAMILY / "build-cache" / "helper-regressions"
        fixtures.mkdir(parents=True, exist_ok=True)
        temporary = tempfile.TemporaryDirectory(prefix="notices-", dir=fixtures)
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.artifact = self.directory / "application.exe"
        self.artifact.write_bytes(b"owned fixture executable")
        self.notices = load("notice_fixture", FAMILY / "centeral/distribution_notices.py")

    def assert_process_wrap(self, sidecar):
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            self.assertEqual(
                (sidecar / "process-wrap" / name).read_bytes(),
                (FAMILY / "centeralssh/crates/process-wrap" / name).read_bytes(),
            )

    def test_main_fixed_notices_include_first_party_bytes_and_manifest(self):
        source = self.directory / "source" / "centeral"
        for relative, _ in self.notices._DESKTOP_NOTICES:
            path = source / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(("notice fixture: " + relative + "\n").encode())
        first_party = {"LICENSE": b"GPL-3.0-only license fixture\n",
                       "NOTICE": b"First-party attribution fixture\n"}
        for name, content in first_party.items():
            (source / name).write_bytes(content)
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            (source / name).write_bytes(b"legacy root text\n")
        with patch.object(self.notices, "ROOT", source):
            sidecar = self.notices.copy_desktop_notices(self.artifact)
            manifest = self.notices.desktop_notice_manifest(sidecar)
        for name, content in first_party.items():
            self.assertEqual((sidecar / name).read_bytes(), content)
            self.assertEqual(manifest[name], {
                "sha256": hashlib.sha256(content).hexdigest(), "bytes": len(content),
            })
        self.assertFalse((sidecar / "LICENSE-MIT").exists())
        self.assertFalse((sidecar / "LICENSE-APACHE").exists())
        self.assertIn("process-wrap/LICENSE-MIT", manifest)
        # Both first-party files are required before replacing an existing sidecar.
        for name in first_party:
            with self.subTest(missing=name):
                (source / name).unlink()
                previous = (sidecar / "LICENSE").read_bytes()
                with patch.object(self.notices, "ROOT", source), self.assertRaises(FileNotFoundError):
                    self.notices.copy_desktop_notices(self.artifact)
                self.assertEqual((sidecar / "LICENSE").read_bytes(), previous)
                (source / name).write_bytes(first_party[name])

    def test_linux_project_notices_exclude_legacy_root_licenses(self):
        collector = load("project_notice_fixture", FAMILY / "centeral/scripts/package-linux.py")
        source = self.directory / "source"
        source.mkdir()
        names = ("LICENSE", "NOTICE", "THIRD_PARTY_LICENSES.md")
        for name in (*names, "LICENSE-MIT", "LICENSE-APACHE"):
            (source / name).write_bytes(("exact fixture: " + name + "\n").encode())
        output = self.directory / "package"
        with patch.object(collector, "ROOT", source):
            collector.package_project_notices(output)
        self.assertEqual({p.name for p in (output / "share").iterdir()}, set(names))
        for name in names:
            self.assertEqual((output / "share" / name).read_bytes(), (source / name).read_bytes())

    def test_ssh_first_party_notices_are_its_own_exact_bytes(self):
        sidecar = self.notices.copy_ssh_desktop_notices(self.artifact)
        for name in ("LICENSE", "NOTICE"):
            self.assertEqual((sidecar / name).read_bytes(), (FAMILY / "centeralssh" / name).read_bytes())
        self.assert_process_wrap(sidecar)
        self.assertFalse((sidecar / "LICENSE-MIT").exists())
        self.assertFalse((sidecar / "LICENSE-APACHE").exists())

    def test_gpl_repository_notices_override_legacy_root_but_not_vendor_licenses(self):
        collector = load("gpl_notice_fixture", FAMILY / "centeral/scripts/package-linux.py")
        source = self.directory / "source"
        source.mkdir()
        for name in ("LICENSE", "NOTICE", "LICENSE-MIT", "LICENSE-APACHE"):
            (source / name).write_bytes(("repository fixture: " + name + "\n").encode())
        workspace = source / "crates" / "centeral-core"
        vendor = source / "crates" / "vendor"
        workspace.mkdir(parents=True)
        vendor.mkdir()
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            (vendor / name).write_bytes(("vendor fixture: " + name + "\n").encode())
        for label, name, directory, expression, origin, expected in (
            ("root", "centeral", source, "GPL-3.0-only", source, {"LICENSE", "NOTICE"}),
            ("workspace", "centeral-core", workspace, "GPL-3.0-only", source, {"LICENSE", "NOTICE"}),
            ("vendor", "vendor", vendor, "MIT OR Apache-2.0", vendor, {"LICENSE-MIT", "LICENSE-APACHE"}),
        ):
            with self.subTest(package=label):
                metadata = {"packages": [{"id": label, "name": name, "version": "1",
                    "source": None, "license": expression, "manifest_path": str(directory / "Cargo.toml")}],
                    "resolve": {"nodes": [{"id": label, "deps": []}]}}
                output = self.directory / label
                with patch.object(collector, "ROOT", source):
                    collector.package_dependency_notices(metadata, output, root_packages=(name,))
                index = json.loads((output / "share/dependency-notices.json").read_text())
                self.assertEqual(index[0]["license_expression"], expression)
                files = {Path(row["path"]).name.split("-", 1)[1]: output / row["path"]
                         for row in index[0]["files"]}
                self.assertEqual(set(files), expected)
                for name, path in files.items():
                    self.assertEqual(path.read_bytes(), (origin / name).read_bytes())

    def test_imports_cannot_inherit_first_party_gpl_or_legacy_root_texts(self):
        collector = load("import_notice_fixture", FAMILY / "centeral/scripts/package-linux.py")
        root = self.directory / "source"
        root.mkdir()
        for name in ("LICENSE", "NOTICE", "LICENSE-MIT", "LICENSE-APACHE"):
            (root / name).write_bytes(b"first-party or historical root text\n")
        for name, relative, expression, filename in (
            ("hyperbee", "crates/hyperbee", "MIT OR Apache-2.0", "LICENSE-MIT"),
            ("hyperdrive-rs", "crates/hyperdrive", "Apache-2.0", "LICENSE-APACHE"),
            ("iced_runtime", "crates/vendor/iced_runtime-0.14.0", "MIT", "LICENSE"),
        ):
            with self.subTest(component=name):
                source = root / relative
                source.mkdir(parents=True)
                package = {"id": name, "name": name, "version": "1", "source": None,
                           "license": expression, "manifest_path": str(source / "Cargo.toml")}
                metadata = {"packages": [package], "resolve": {"nodes": [{"id": name, "deps": []}]}}
                output = self.directory / name
                with patch.object(collector, "ROOT", root):
                    with self.assertRaisesRegex(ValueError, "No actual license file"):
                        collector.package_dependency_notices(metadata, output, root_packages=(name,))
                    self.assertFalse(output.exists())
                    content = (name + " exact upstream license fixture\n").encode()
                    (source / filename).write_bytes(content)
                    collector.package_dependency_notices(metadata, output, root_packages=(name,))
                index = json.loads((output / "share/dependency-notices.json").read_text())
                self.assertEqual(index[0]["license_expression"], expression)
                self.assertEqual(len(index[0]["files"]), 1)
                self.assertEqual((output / index[0]["files"][0]["path"]).read_bytes(), content)

    def test_sibling_first_party_uses_its_own_root_not_main(self):
        collector = load("sibling_notice_fixture", FAMILY / "centeral/scripts/package-linux.py")
        main = self.directory / "family/centeral"
        sync = main.parent / "centeralsync"
        package = sync / "crates/centeralsync-core"
        main.mkdir(parents=True)
        package.mkdir(parents=True)
        for root in (main, sync):
            for name in ("LICENSE", "NOTICE"):
                (root / name).write_bytes((root.name + " " + name + "\n").encode())
        metadata = {"packages": [{"id": "sync", "name": "centeralsync-core", "version": "1",
            "source": None, "license": "GPL-3.0-only", "manifest_path": str(package / "Cargo.toml")}],
            "resolve": {"nodes": [{"id": "sync", "deps": []}]}}
        output = self.directory / "package"
        with patch.object(collector, "ROOT", main):
            collector.package_dependency_notices(metadata, output, root_packages=("centeralsync-core",))
        index = json.loads((output / "share/dependency-notices.json").read_text())
        for row in index[0]["files"]:
            path = output / row["path"]
            self.assertEqual(path.read_bytes(), (sync / path.name.split("-", 1)[1]).read_bytes())

    def test_android_first_party_notices_are_exact_and_unique(self):
        root = FAMILY / "centeral"
        assets = root / "android/app/src/main/assets"
        entries = {f"assets/{name}": (assets / name).read_bytes() for name in (
            "third_party/NOTICE.txt", "third_party/peeroxide/THIRD_PARTY_NOTICES",
            "third_party/endpoint_dns/THIRD_PARTY_NOTICES", "third_party/material_icons/LICENSE.txt",
            "third_party/material_icons/NOTICE.txt",
        )}
        entries.update({f"assets/notices/centeral/{name}": (root / name).read_bytes()
                        for name in ("LICENSE", "NOTICE")})
        for filename in ("LICENSE", "NOTICE"):
            tested = "assets/notices/centeral/" + filename
            for variant in ("exact", "missing", "altered", "duplicate"):
                with self.subTest(member=tested, variant=variant):
                    buffer = io.BytesIO()
                    with zipfile.ZipFile(buffer, "w") as archive:
                        for name, content in entries.items():
                            if name == tested and variant == "missing":
                                continue
                            archive.writestr(name, content + (b"changed" if name == tested and variant == "altered" else b""))
                        if variant == "duplicate":
                            with warnings.catch_warnings():
                                warnings.simplefilter("ignore", UserWarning)
                                archive.writestr(tested, entries[tested])
                    with zipfile.ZipFile(buffer) as archive:
                        if variant == "exact":
                            self.notices.validate_android_notices(archive)
                        else:
                            with self.assertRaisesRegex(ValueError, tested):
                                self.notices.validate_android_notices(archive)

    def test_main_keeps_existing_notices_and_adds_exact_process_wrap(self):
        sidecar = self.notices.copy_desktop_notices(self.artifact)
        self.assert_process_wrap(sidecar)
        self.assertEqual(
            (sidecar / "openh264/UPSTREAM-LICENSE").read_bytes(),
            (FAMILY / "centeral/third_party/openh264/UPSTREAM-LICENSE").read_bytes(),
        )
        manifest = self.notices.desktop_notice_manifest(sidecar)
        self.assertIn("process-wrap/LICENSE-MIT", manifest)
        self.assertIn("process-wrap/LICENSE-APACHE", manifest)
        peeroxide_source = FAMILY / "centeral/crates/peeroxide/THIRD_PARTY_NOTICES"
        peeroxide_output = sidecar / "peeroxide/THIRD_PARTY_NOTICES"
        self.assertEqual(peeroxide_output.read_bytes(), peeroxide_source.read_bytes())
        self.assertEqual(manifest["peeroxide/THIRD_PARTY_NOTICES"], {
            "sha256": hashlib.sha256(peeroxide_source.read_bytes()).hexdigest(),
            "bytes": peeroxide_source.stat().st_size,
        })

        dns_source = FAMILY / "centeral/android/app/src/main/assets/third_party/endpoint_dns/THIRD_PARTY_NOTICES"
        self.assertEqual((sidecar / "endpoint-dns/THIRD_PARTY_NOTICES").read_bytes(), dns_source.read_bytes())
        self.assertEqual(manifest["endpoint-dns/THIRD_PARTY_NOTICES"]["sha256"],
                         hashlib.sha256(dns_source.read_bytes()).hexdigest())

    def test_resolved_notice_failure_preserves_existing_sidecar(self):
        source = self.directory / "unlicensed"
        source.mkdir()
        metadata = {"packages": [{"id": "root", "name": "centeral", "version": "1",
            "source": None, "manifest_path": str(source / "Cargo.toml")}],
            "resolve": {"nodes": [{"id": "root", "deps": []}]}}
        sidecar = self.artifact.with_name(self.artifact.name + ".notices")
        sidecar.mkdir()
        previous = sidecar / "THIRD_PARTY_LICENSES.md"
        previous.write_bytes(b"previous notices")
        with self.assertRaisesRegex(ValueError, "No actual license file"):
            self.notices.copy_resolved_desktop_notices(self.artifact, metadata)
        self.assertEqual(previous.read_bytes(), b"previous notices")
        self.assertEqual(list(sidecar.iterdir()), [previous])
        (source / "LICENSE-MIT").write_bytes(b"actual fixture license")
        # Unrelated workspace members must not become extra notice roots.
        metadata["packages"].append({"id": "vpn", "name": "centeral-vpn", "version": "1",
            "source": None, "manifest_path": str(self.directory / "missing/Cargo.toml")})
        metadata["resolve"]["nodes"].append({"id": "vpn", "deps": []})
        for _ in range(2):
            self.notices.copy_resolved_desktop_notices(self.artifact, metadata)
            index = json.loads((sidecar / "share/dependency-notices.json").read_text())
            self.assertEqual([row["name"] for row in index], ["centeral"])
            self.assertEqual((sidecar / index[0]["files"][0]["path"]).read_bytes(),
                             b"actual fixture license")
        self.assert_process_wrap(sidecar)

    def test_windows_product_packages_each_actual_frontend_graph(self):
        helper = load("main_windows_notice_fixture", FAMILY / "centeral/build-debug.py")
        artifacts = [self.artifact, self.directory / "application-tui.exe"]
        response = type("Response", (), {"stdout": '{"packages": []}'})()
        with patch.object(helper, "rust_target", return_value="x86_64-pc-windows-gnu"), \
                patch.object(helper.subprocess, "run", return_value=response) as run, \
                patch.object(helper, "distribution_notice_helper") as notices:
            helper.package_windows_notices(artifacts, "x86_64")
        self.assertEqual(run.call_count, 2)
        for call, feature in zip(run.call_args_list, ("desktop", "tui"), strict=True):
            self.assertEqual(call.args[0], ["cargo", "metadata", "--locked", "--format-version", "1",
                "--filter-platform", "x86_64-pc-windows-gnu", "--no-default-features", "--features", feature])
        self.assertEqual([call.args[0] for call in
            notices.return_value.copy_resolved_desktop_notices.call_args_list], artifacts)

    def test_android_peeroxide_notice_is_exact_and_required_once(self):
        source = FAMILY / "centeral/crates/peeroxide/THIRD_PARTY_NOTICES"
        assets = FAMILY / "centeral/android/app/src/main/assets"
        name = "assets/third_party/peeroxide/THIRD_PARTY_NOTICES"
        notice = source.read_bytes()
        dns_name = "assets/third_party/endpoint_dns/THIRD_PARTY_NOTICES"
        dns_notice = (assets / "third_party/endpoint_dns/THIRD_PARTY_NOTICES").read_bytes()
        self.assertEqual((assets / "third_party/peeroxide/THIRD_PARTY_NOTICES").read_bytes(), notice)
        entries = {
            "assets/notices/centeral/LICENSE": (FAMILY / "centeral/LICENSE").read_bytes(),
            "assets/notices/centeral/NOTICE": (FAMILY / "centeral/NOTICE").read_bytes(),
            "assets/third_party/NOTICE.txt": (assets / "third_party/NOTICE.txt").read_bytes(),
            "assets/third_party/material_icons/LICENSE.txt": (assets / "third_party/material_icons/LICENSE.txt").read_bytes(),
            "assets/third_party/material_icons/NOTICE.txt": (assets / "third_party/material_icons/NOTICE.txt").read_bytes(),
            "assets/xterm/LICENSE": (FAMILY / "centeralssh/android/app/src/main/assets/xterm/LICENSE").read_bytes(),
        }
        for tested_name, tested_notice in ((name, notice), (dns_name, dns_notice)):
            for variant in ("exact", "missing", "altered", "duplicate"):
                with self.subTest(member=tested_name, variant=variant):
                    buffer = io.BytesIO()
                    with zipfile.ZipFile(buffer, "w") as archive:
                        for path, content in entries.items():
                            archive.writestr(path, content)
                        for other_name, other_notice in ((name, notice), (dns_name, dns_notice)):
                            if other_name != tested_name:
                                archive.writestr(other_name, other_notice)
                        if variant != "missing":
                            archive.writestr(tested_name, tested_notice + (b"changed" if variant == "altered" else b""))
                        if variant == "duplicate":
                            with warnings.catch_warnings():
                                warnings.simplefilter("ignore", UserWarning)
                                archive.writestr(tested_name, tested_notice)
                    buffer.seek(0)
                    with zipfile.ZipFile(buffer) as archive:
                        if variant == "exact":
                            self.notices.validate_android_notices(archive)
                        else:
                            with self.assertRaisesRegex(ValueError, tested_name):
                                self.notices.validate_android_notices(archive)

    def test_android_xterm_license_follows_packaged_payload(self):
        assets = FAMILY / "centeral/android/app/src/main/assets"
        mandatory = {f"assets/{path}": (assets / path).read_bytes() for path in (
            "third_party/NOTICE.txt", "third_party/peeroxide/THIRD_PARTY_NOTICES",
            "third_party/endpoint_dns/THIRD_PARTY_NOTICES", "third_party/material_icons/LICENSE.txt",
            "third_party/material_icons/NOTICE.txt",
        )}
        mandatory.update({f"assets/notices/centeral/{name}": (FAMILY / "centeral" / name).read_bytes()
                          for name in ("LICENSE", "NOTICE")})
        license_name = "assets/xterm/LICENSE"
        license_bytes = (FAMILY / "centeralssh/android/app/src/main/assets/xterm/LICENSE").read_bytes()
        for variant in ("absent", "directory-only", "present", "missing-license", "altered-license"):
            with self.subTest(variant=variant):
                buffer = io.BytesIO()
                with zipfile.ZipFile(buffer, "w") as archive:
                    for name, value in mandatory.items():
                        archive.writestr(name, value)
                    if variant == "directory-only":
                        archive.writestr("assets/xterm/", b"")
                    if variant in ("present", "missing-license", "altered-license"):
                        archive.writestr("assets/xterm/xterm.js", b"synthetic fixture payload")
                    if variant == "present":
                        archive.writestr(license_name, license_bytes)
                    if variant == "altered-license":
                        archive.writestr(license_name, b"different license")
                with zipfile.ZipFile(buffer) as archive:
                    if variant in ("missing-license", "altered-license"):
                        with self.assertRaisesRegex(ValueError, license_name):
                            self.notices.validate_android_notices(archive)
                    else:
                        self.notices.validate_android_notices(archive)

    def test_ssh_desktop_cli_writes_scoped_real_notices(self):
        helper = load("ssh_notice_fixture", FAMILY / "centeralssh/build-debug.py")
        before = self.artifact.read_bytes()
        unrelated = self.directory / "keep.txt"
        unrelated.write_text("preserved")
        with patch.object(helper, "build_desktop", return_value=self.artifact), \
                patch("sys.argv", ["build-debug.py", "windows", "--arch", "x86_64"]), \
                redirect_stdout(io.StringIO()):
            helper.main()
        sidecar = self.artifact.with_name(self.artifact.name + ".notices")
        self.assert_process_wrap(sidecar)
        self.assertEqual(
            (sidecar / "fonts/OFL-SpaceGrotesk.txt").read_bytes(),
            (FAMILY / "centeral/assets/OFL-SpaceGrotesk.txt").read_bytes(),
        )
        self.assertEqual(
            (sidecar / "THIRD_PARTY_LICENSES.md").read_bytes(),
            (FAMILY / "centeralssh/THIRD_PARTY_LICENSES.md").read_bytes(),
        )
        self.assertEqual({str(p.relative_to(sidecar)) for p in sidecar.rglob("*") if p.is_file()}, {
            "LICENSE", "NOTICE",
            "THIRD_PARTY_LICENSES.md", "fonts/OFL-SpaceGrotesk.txt",
            "process-wrap/LICENSE-MIT", "process-wrap/LICENSE-APACHE",
        })
        self.assertEqual(self.artifact.read_bytes(), before)
        self.assertEqual(unrelated.read_text(), "preserved")

    def test_missing_license_fails_before_changing_existing_sidecar(self):
        source = self.directory / "sources" / "centeral"
        source.mkdir(parents=True)
        for relative, _ in self.notices._SSH_DESKTOP_NOTICES:
            if relative.endswith("process-wrap/LICENSE-APACHE"):
                continue
            destination = source / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes((FAMILY / "centeral" / relative).read_bytes())
        sidecar = self.artifact.with_name(self.artifact.name + ".notices")
        sidecar.mkdir()
        previous = sidecar / "THIRD_PARTY_LICENSES.md"
        previous.write_bytes(b"old notice must survive failed packaging")
        with patch.object(self.notices, "ROOT", source), self.assertRaises(FileNotFoundError):
            self.notices.copy_ssh_desktop_notices(self.artifact)
        self.assertEqual(previous.read_bytes(), b"old notice must survive failed packaging")
        self.assertEqual(list(sidecar.iterdir()), [previous])

    def test_android_cli_does_not_add_desktop_sidecar(self):
        helper = load("ssh_android_notice_fixture", FAMILY / "centeralssh/build-debug.py")
        with patch.object(helper, "build_android", return_value=self.artifact), \
                patch.object(helper, "distribution_notice_helper") as notices, \
                patch("sys.argv", ["build-debug.py", "android"]), \
                redirect_stdout(io.StringIO()):
            helper.main()
        notices.assert_not_called()
        self.assertFalse(self.artifact.with_name(self.artifact.name + ".notices").exists())


if __name__ == "__main__":
    unittest.main()
