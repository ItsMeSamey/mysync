#!/usr/bin/env python3
"""Offline tests for MySync's Windows package layout."""
from __future__ import annotations

import hashlib
import importlib.util
import io
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch
import xml.etree.ElementTree as ET
import zipfile

spec = importlib.util.spec_from_file_location("package_windows", Path(__file__).with_name("package-windows.py"))
assert spec is not None and spec.loader is not None
package = importlib.util.module_from_spec(spec)
spec.loader.exec_module(package)

NS = {"m": "http://schemas.microsoft.com/appx/manifest/foundation/windows10",
      "uap": "http://schemas.microsoft.com/appx/manifest/uap/windows10",
      "uap10": "http://schemas.microsoft.com/appx/manifest/uap/windows10/10",
      "rescap": "http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"}


def pe(machine, *, dll=False):
    data = bytearray(200)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 60, 64)
    data[64:68] = b"PE\0\0"
    struct.pack_into("<H", data, 68, machine)
    struct.pack_into("<HHH", data, 84, 112, 0x2002 if dll else 0x0002, 0x20B)
    return bytes(data)


def layout_fixture(root):
    vendor = root / "wintun.zip"
    dll = pe(0x8664, dll=True)
    license_text = b"exact vendor license\r\n"
    with zipfile.ZipFile(vendor, "w") as archive:
        archive.writestr("wintun/bin/amd64/wintun.dll", dll)
        archive.writestr("wintun/bin/arm64/wintun.dll", pe(0xAA64, dll=True))
        archive.writestr("wintun/LICENSE.txt", license_text)
    for name in package.PROGRAMS:
        (root / name).write_bytes(pe(0x8664))
    for name in ("LICENSE", "NOTICE"):
        (root / name).write_bytes(b"fixture " + name.encode())
    args = root, vendor, "x64", "x86_64-pc-windows-msvc", "Smallthingz.Centeral", "CN=Publisher", "Publisher", "1.0.0.0"
    digest = hashlib.sha256(vendor.read_bytes()).hexdigest()
    return args, digest, dll, license_text


class PackageTests(unittest.TestCase):
    def test_manifest_layout_and_restricted_capabilities(self):
        manifest = ET.fromstring(package.render_manifest("Smallthingz.Centeral", 'CN=Sample & "Partner"',
                                                        "Sample & Partner", "1.2.3.0", "x64"))
        identity = manifest.find("m:Identity", NS)
        self.assertEqual(identity.get("Publisher"), 'CN=Sample & "Partner"')
        self.assertEqual(identity.get("ProcessorArchitecture"), "x64")
        applications = manifest.findall("m:Applications/m:Application", NS)
        self.assertEqual(manifest.findtext("m:Properties/m:DisplayName", namespaces=NS), "MySync")
        self.assertEqual(applications[0].get("Id"), "Centeral")
        self.assertEqual(applications[0].get("Executable"), "mysync.exe")
        self.assertEqual(applications[0].find("uap:VisualElements", NS).get("DisplayName"), "MySync")
        self.assertEqual(tuple(app.get("Executable") for app in applications), package.PROGRAMS)
        self.assertEqual(applications[1].find("uap:VisualElements", NS).get("AppListEntry"), "none")
        self.assertEqual({app.get(f"{{{NS['uap10']}}}RuntimeBehavior") for app in applications}, {"packagedClassicApp"})
        self.assertEqual({app.get(f"{{{NS['uap10']}}}TrustLevel") for app in applications}, {"mediumIL"})
        self.assertEqual({item.get("Name") for item in manifest.findall("m:Capabilities/rescap:Capability", NS)},
                         {"allowElevation", "runFullTrust"})

    def test_pe_rejects_wrong_architecture_or_role(self):
        with self.assertRaises(ValueError):
            package.pe_matches(io.BytesIO(pe(0xAA64)), 0x8664, dll=False)
        with self.assertRaises(ValueError):
            package.pe_matches(io.BytesIO(pe(0x8664)), 0x8664, dll=True)
        with self.assertRaises(ValueError):
            package.pe_matches(io.BytesIO(pe(0x8664, dll=True)), 0x8664, dll=False)

    def test_fixed_layout_keeps_vendor_dll_and_license_bytes(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            args, digest, dll, license_text = layout_fixture(root)
            output = root / "layout"
            with self.assertRaisesRegex(ValueError, "unmodified official"):
                package.stage(output, *args)
            self.assertFalse(output.exists())
            with patch.object(package, "ROOT", root), patch.object(package, "WINTUN_ARCHIVE_SHA256", digest), \
                    patch.object(package, "collect_notices") as notices:
                wrong_arch = root / "wrong-architecture"
                with self.assertRaisesRegex(ValueError, "architecture"):
                    package.stage(wrong_arch, *args[:2], "arm64", "aarch64-pc-windows-msvc", *args[4:])
                self.assertFalse((wrong_arch / "AppxManifest.xml").exists())
                package.stage(output, *args)
                notices.assert_called_once_with(output, "x86_64-pc-windows-msvc")
                with self.assertRaises(FileExistsError):
                    package.stage(output, *args)
            self.assertFalse((output / "INCOMPLETE").exists())
            self.assertEqual((output / "wintun.dll").read_bytes(), dll)
            self.assertEqual((output / "share/notices/wintun/LICENSE.txt").read_bytes(), license_text)
            for name in ("LICENSE", "NOTICE"):
                self.assertEqual((output / name).read_bytes(), (root / name).read_bytes())
            self.assertFalse((output / "LICENSE-MIT").exists())
            self.assertFalse((output / "LICENSE-APACHE").exists())
            for filename, size in package.ASSETS.items():
                png = (output / "Assets" / filename).read_bytes()
                self.assertEqual(png[:8], b"\x89PNG\r\n\x1a\n")
                self.assertEqual(struct.unpack_from(">II", png, 16), (size, size))


    def test_uses_the_explicit_matching_build_target_for_notices(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            args, digest, _, _ = layout_fixture(root)
            output = root / "layout"
            with patch.object(package, "ROOT", root), patch.object(package, "WINTUN_ARCHIVE_SHA256", digest), \
                    patch.object(package, "collect_notices") as notices, \
                    patch.object(package, "scan_pe_imports", return_value={"kernel32.dll"}):
                with self.assertRaisesRegex(ValueError, "does not match MSIX architecture"):
                    package.stage(output, *args[:3], "aarch64-pc-windows-msvc", *args[4:])
                self.assertFalse(output.exists())
                package.stage(output, *args[:3], "x86_64-pc-windows-gnu", *args[4:])
                notices.assert_called_once_with(output, "x86_64-pc-windows-gnu")

    def test_import_parser_inspects_delay_descriptors_and_refuses_missing_tables(self):
        headers = "    ImportTableRVA: 0x1000\n    DelayImportDescriptorRVA: 0x2000\n"
        imports = "Import {\n  Name: KERNEL32.dll\n}\n"
        delayed = "DelayImport {\n  Name: foo.dll\n  Import {\n    Symbol: Read\n  }\n}\n"
        self.assertEqual(package.imports_from_readobj(headers + imports + delayed), {"kernel32.dll", "foo.dll"})
        with self.assertRaisesRegex(ValueError, "DelayImport"):
            package.imports_from_readobj(headers + imports)

    def test_gnu_runtime_closes_transitive_imports_with_exact_dlls_and_notices(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            args, digest, _, _ = layout_fixture(root)
            output = root / "layout"
            reference = root / "mingw.json"
            sources = root / "qualified"
            sources.mkdir()

            def keep(relative, payload):
                path = sources / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(payload)
                return {"path": str(path), "bytes": len(payload), "sha256": hashlib.sha256(payload).hexdigest()}

            qualified_dlls = {name: {"source": keep(name, pe(0x8664, dll=True))} for name in package.GNU_RUNTIME}
            qualified_notices = {name: {"packaged": keep(name, name.encode())} for name in package.GNU_NOTICES}
            reference.write_text(json.dumps({"status": "PASS", "pe": {"bundled_runtime_dll_closure": qualified_dlls},
                                             "toolchain_notices": qualified_notices}))
            imports = {"mysync.exe": {"libstdc++-6.dll"}, "libstdc++-6.dll": {"libgcc_s_seh-1.dll"},
                       "libgcc_s_seh-1.dll": {"libwinpthread-1.dll"}}

            def scan(image):
                self.assertTrue(image.is_file())
                return imports.get(image.name, {"kernel32.dll"})

            with patch.object(package, "ROOT", root), patch.object(package, "WINTUN_ARCHIVE_SHA256", digest), \
                    patch.object(package, "scan_pe_imports", side_effect=scan), patch.object(package, "collect_notices"):
                package.stage(output, *args[:3], package.GNU_TARGET, *args[4:], reference)
                rejected = root / "unknown-import"
                imports[package.PROGRAMS[1]] = {"foreign-dependency.dll"}
                with self.assertRaisesRegex(ValueError, "Unclassified Windows import"):
                    package.stage(rejected, *args[:3], package.GNU_TARGET, *args[4:], reference)
                self.assertFalse((rejected / "AppxManifest.xml").exists())
            notice_root = output / "share/notices/mingw"
            report = json.loads((notice_root / "imports.json").read_bytes())
            self.assertEqual(set(report["runtime_sha256"]), package.GNU_RUNTIME)
            for name, record in qualified_dlls.items():
                self.assertEqual(package.sha256_file(output / name), record["source"]["sha256"])
            for name, record in qualified_notices.items():
                self.assertEqual(package.sha256_file(notice_root / name), record["packaged"]["sha256"])

    def test_notice_failure_keeps_partial_layout_unpackageable_and_fresh_retry_completes(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            args, digest, _, _ = layout_fixture(root)
            failed, retry = root / "failed", root / "retry"

            def fail_notices(output, target):
                self.assertEqual((output, target), (failed, "x86_64-pc-windows-msvc"))
                self.assertFalse((output / "AppxManifest.xml").exists())
                (output / "partial-notice.txt").write_bytes(b"incomplete")
                raise ValueError("required license unavailable")

            with patch.object(package, "ROOT", root), patch.object(package, "WINTUN_ARCHIVE_SHA256", digest):
                with patch.object(package, "collect_notices", side_effect=fail_notices):
                    with self.assertRaisesRegex(ValueError, "required license unavailable"):
                        package.stage(failed, *args)
                self.assertTrue((failed / "INCOMPLETE").is_file())
                self.assertFalse((failed / "AppxManifest.xml").exists())
                with patch.object(package, "collect_notices"):
                    package.stage(retry, *args)
                self.assertEqual(ET.parse(retry / "AppxManifest.xml").getroot().tag, f"{{{NS['m']}}}Package")
                self.assertFalse((retry / "INCOMPLETE").exists())
                self.assertFalse((failed / "AppxManifest.xml").exists())

    def test_validates_the_copied_executable_before_collecting_notices(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            args, digest, _, _ = layout_fixture(root)
            output = root / "layout"
            copy = package.shutil.copyfile

            def replace_while_copying(source, destination):
                copy(source, destination)
                if source.name == package.PROGRAMS[1]:
                    destination.write_bytes(pe(0x8664, dll=True))

            with patch.object(package, "ROOT", root), patch.object(package, "WINTUN_ARCHIVE_SHA256", digest), \
                    patch.object(package.shutil, "copyfile", side_effect=replace_while_copying), \
                    patch.object(package, "collect_notices") as notices:
                with self.assertRaisesRegex(ValueError, "executable/DLL role"):
                    package.stage(output, *args)
                notices.assert_not_called()
            self.assertFalse((output / "AppxManifest.xml").exists())


if __name__ == "__main__":
    unittest.main()
