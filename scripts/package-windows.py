#!/usr/bin/env python3
"""Stage a Centeral MSIX layout from existing Windows release binaries."""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
from xml.sax.saxutils import escape
import zipfile
import zlib

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "packaging/windows/AppxManifest.xml"
PROGRAMS = ("centeral.exe", "centeral-windows-adapter-helper.exe")
ARCHITECTURES = {
    "x64": (("x86_64-pc-windows-msvc", "x86_64-pc-windows-gnu"), "amd64", 0x8664),
    "arm64": (("aarch64-pc-windows-msvc",), "arm64", 0xAA64),
}
WINTUN_VERSION = "0.14.1"
WINTUN_ARCHIVE_SHA256 = "07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51"
WINTUN_ARCHIVE_URL = "https://www.wintun.net/builds/wintun-0.14.1.zip"
ASSETS = {"StoreLogo.png": 50, "Square150x150Logo.png": 150, "Square44x44Logo.png": 44}
ROOTS = ("centeral", "centeral-vpn")

GNU_TARGET = "x86_64-pc-windows-gnu"
GNU_RUNTIME = frozenset(("libstdc++-6.dll", "libgcc_s_seh-1.dll", "libwinpthread-1.dll"))
GNU_NOTICES = (
    "GCC-RUNTIME-LIBRARY-EXCEPTION-3.1.txt", "GPL-3.0-only.txt", "GPL-3.0-or-later.txt",
    "mingw-w64-crt/COPYING.MinGW-w64-runtime.txt", "mingw-w64-crt/COPYING.MinGW-w64.txt",
    "mingw-w64-winpthreads/COPYING.MinGW-w64-runtime.txt", "mingw-w64-winpthreads/COPYING.MinGW-w64.txt",
)
# Windows components observed in the retained Centeral imports and the pinned
# Wintun DLL. A new name needs an explicit classification or release input.
WINDOWS_IMPORTS = frozenset("""
advapi32.dll api-ms-win-appmodel-runtime-l1-1-1.dll combase.dll api-ms-win-core-synch-l1-2-0.dll api-ms-win-core-winrt-error-l1-1-0.dll
api-ms-win-core-winrt-l1-1-0.dll api-ms-win-crt-convert-l1-1-0.dll
api-ms-win-crt-environment-l1-1-0.dll api-ms-win-crt-filesystem-l1-1-0.dll
api-ms-win-crt-heap-l1-1-0.dll api-ms-win-crt-locale-l1-1-0.dll api-ms-win-crt-math-l1-1-0.dll
api-ms-win-crt-private-l1-1-0.dll api-ms-win-crt-runtime-l1-1-0.dll
api-ms-win-crt-stdio-l1-1-0.dll api-ms-win-crt-string-l1-1-0.dll api-ms-win-crt-time-l1-1-0.dll
api-ms-win-crt-utility-l1-1-0.dll api-ms-win-devices-query-l1-1-0.dll
api-ms-win-devices-swdevice-l1-1-0.dll api-ms-win-shcore-scaling-l1-1-1.dll bcrypt.dll
bcryptprimitives.dll cfgmgr32.dll coremessaging.dll d3d11.dll dwmapi.dll gdi32.dll
imm32.dll iphlpapi.dll kernel32.dll nci.dll ntdll.dll ole32.dll oleaut32.dll opengl32.dll
propsys.dll rpcrt4.dll setupapi.dll shell32.dll shlwapi.dll uiautomationcore.dll user32.dll
userenv.dll uxtheme.dll version.dll ws2_32.dll
""".split())


def regular(path: Path) -> Path:
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError(f"Expected a regular file: {path}")
    return path


def pe_matches(stream, machine: int, *, dll: bool) -> None:
    header = stream.read(64)
    if len(header) != 64 or header[:2] != b"MZ":
        raise ValueError("Missing Windows executable header")
    offset = struct.unpack_from("<I", header, 60)[0]
    if not 64 <= offset <= 1024 * 1024:
        raise ValueError("Invalid Windows executable header location")
    stream.seek(offset)
    pe = stream.read(26)
    if len(pe) != 26 or pe[:4] != b"PE\0\0":
        raise ValueError("Missing PE header")
    architecture = struct.unpack_from("<H", pe, 4)[0]
    optional_size, flags, optional_magic = struct.unpack_from("<HHH", pe, 20)
    if architecture != machine or optional_size < 112 or optional_magic != 0x20B \
            or not (flags & 0x0002) or bool(flags & 0x2000) != dll:
        raise ValueError("PE architecture or executable/DLL role does not match the package")


def wintun_payload(path: Path, vendor_arch: str, machine: int) -> tuple[bytes, bytes]:
    path = regular(path)
    with path.open("rb") as archive_file:
        archive = archive_file.read(32 * 1024 * 1024 + 1)
    if hashlib.sha256(archive).hexdigest() != WINTUN_ARCHIVE_SHA256:
        raise ValueError(f"Supply the unmodified official Wintun {WINTUN_VERSION} ZIP")
    with zipfile.ZipFile(io.BytesIO(archive)) as vendor:
        dll = vendor.read(f"wintun/bin/{vendor_arch}/wintun.dll")
        license_text = vendor.read("wintun/LICENSE.txt")
    pe_matches(io.BytesIO(dll), machine, dll=True)
    if not license_text:
        raise ValueError("The official Wintun binary license is missing")
    return dll, license_text


def render_manifest(name: str, publisher: str, publisher_display: str, version: str, arch: str) -> str:
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9.-]{1,48}[A-Za-z0-9]", name):
        raise ValueError("Supply the release MSIX identity name")
    if not re.fullmatch(r"[0-9]{1,5}(?:\.[0-9]{1,5}){3}", version) \
            or any(int(part) > 65535 for part in version.split(".")):
        raise ValueError("Supply a four-part MSIX version")
    for value in (publisher, publisher_display):
        if not value.strip() or any(ord(character) < 32 for character in value):
            raise ValueError("Supply the release publisher identity and display name")
    values = {"IDENTITY": name, "PUBLISHER": publisher, "PUBLISHER_DISPLAY": publisher_display,
              "VERSION": version, "ARCH": arch}
    return re.sub(r"@([A-Z_]+)@", lambda match: escape(values[match[1]], {'"': "&quot;"}),
                  MANIFEST.read_text(encoding="utf-8"))


def logo(size: int) -> bytes:
    # The Centeral link mark from Android's ic_launcher vector, rendered at
    # the base MSIX asset sizes without adding a graphics build dependency.
    foreground = bytes.fromhex("78d7c2")
    background = bytes.fromhex("151d20")
    raw = bytearray()
    for row in range(size):
        raw.append(0)
        for column in range(size):
            x, y = ((position + 0.5) * 108 / size for position in (column, row))
            dx = max(36 - x, 0, x - 80)
            dy = max(33 - y, 0, y - 75)
            card = dx * dx + dy * dy <= 64
            first = 34 <= x < 46 and 39 <= y < 51
            second = 62 <= x < 74 and 57 <= y < 69
            t = max(0, min(1, ((x - 44) * 21 + (y - 48) * 12) / 585))
            connector = (x - 44 - 21 * t) ** 2 + (y - 48 - 12 * t) ** 2 <= 6.25
            raw.extend(foreground if card and not (first or second or connector) else background)

    def chunk(label: bytes, payload: bytes) -> bytes:
        return struct.pack(">I", len(payload)) + label + payload + struct.pack(">I", zlib.crc32(label + payload))

    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


def load_script(path: Path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    if spec is None or spec.loader is None:
        raise ValueError(f"Notice collector unavailable: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def collect_notices(output: Path, target: str) -> None:
    result = subprocess.run(["cargo", "metadata", "--locked", "--offline", "--format-version", "1",
                             "--filter-platform", target, "--no-default-features",
                             "--features", "centeral/desktop,centeral-vpn/windows-adapter-helper"],
                            cwd=ROOT, check=True, stdout=subprocess.PIPE)
    source = json.loads(result.stdout)
    packages = {item["id"]: item["name"] for item in source["packages"]}
    required = {"centeral": "desktop", "centeral-vpn": "windows-adapter-helper"}
    for name, feature in required.items():
        matches = [node for node in source["resolve"]["nodes"] if packages[node["id"]] == name]
        if len(matches) != 1 or feature not in matches[0]["features"]:
            raise ValueError(f"Locked Windows notice graph is missing {name}/{feature}")
    load_script(ROOT / "distribution_notices.py").copy_desktop_notices(output / PROGRAMS[0])
    load_script(ROOT / "scripts/package-linux.py").package_dependency_notices(source, output, root_packages=ROOTS)


def imports_from_readobj(raw: str) -> set[str]:
    import_sections = re.findall(r"^(Import|DelayImport) \{\s*$", raw, re.MULTILINE)
    imports = re.findall(r"^(?:Import|DelayImport) \{\r?\n  Name: (\S+)[ \t]*$", raw, re.MULTILINE)
    if len(raw) > 2 * 1024 * 1024 or len(import_sections) != len(imports) or len(imports) > 256:
        raise ValueError("Invalid or oversized PE import table")
    for section, address in (("Import", "ImportTableRVA"), ("DelayImport", "DelayImportDescriptorRVA")):
        values = re.findall(rf"^\s+{address}: 0x([0-9A-Fa-f]+)$", raw, re.MULTILINE)
        if len(values) != 1 or bool(int(values[0], 16)) != (section in import_sections):
            raise ValueError(f"Could not classify {section} table")
    if any(not re.fullmatch(r"[A-Za-z0-9_.+-]+\.dll", name, re.IGNORECASE) for name in imports):
        raise ValueError("Unexpected PE import name")
    return {name.lower() for name in imports}


def scan_pe_imports(path: Path) -> set[str]:
    result = subprocess.run(["llvm-readobj", "--file-headers", "--coff-imports", str(path)], check=True,
                            stdout=subprocess.PIPE, text=True, encoding="utf-8", timeout=15)
    return imports_from_readobj(result.stdout)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def copy_qualified(reference: dict, destination: Path, *, maximum_bytes: int) -> str:
    source = regular(Path(reference["path"]))
    expected_hash = reference["sha256"]
    expected_size = reference["bytes"]
    if (source.name.casefold() != destination.name.casefold()
            or not re.fullmatch(r"[a-f0-9]{64}", expected_hash)
            or not 0 < expected_size <= maximum_bytes or source.stat().st_size != expected_size):
        raise ValueError(f"Invalid qualified MinGW input for {destination.name}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, destination)
    if destination.stat().st_size != expected_size or sha256_file(destination) != expected_hash:
        raise ValueError(f"MinGW input changed: {destination.name}")
    return expected_hash


def stage_gnu_runtime(output: Path, qualification_path: Path | None, machine: int) -> None:
    inspected: dict[str, list[str]] = {}
    bundled: dict[str, str] = {}
    qualification = None
    pending = set(PROGRAMS) | {"wintun.dll"}
    while pending:
        image = min(pending)
        pending.remove(image)
        if image in inspected:
            continue
        names = scan_pe_imports(output / image)
        inspected[image] = sorted(names)
        for name in sorted(names - WINDOWS_IMPORTS):
            if name not in GNU_RUNTIME:
                raise ValueError(f"Unclassified Windows import {name} in {image}")
            if name in bundled:
                continue
            if qualification is None:
                if qualification_path is None:
                    raise ValueError(f"Supply the matching MinGW qualification for {name}")
                reference_file = regular(qualification_path)
                if reference_file.stat().st_size > 1024 * 1024:
                    raise ValueError("Oversized MinGW qualification")
                qualification = json.loads(reference_file.read_bytes())
                if qualification.get("status") != "PASS":
                    raise ValueError("MinGW qualification is incomplete")
            try:
                reference = qualification["pe"]["bundled_runtime_dll_closure"][name]["source"]
            except (KeyError, TypeError) as error:
                raise ValueError(f"No qualified input for {name}") from error
            destination = output / name
            bundled[name] = copy_qualified(reference, destination, maximum_bytes=32 * 1024 * 1024)
            with destination.open("rb") as stream:
                pe_matches(stream, machine, dll=True)
            pending.add(name)
    notice_directory = output / "share/notices/mingw"
    notice_directory.mkdir(parents=True)
    notices = {}
    if qualification is not None:
        for filename in GNU_NOTICES:
            try:
                reference = qualification["toolchain_notices"][filename]["packaged"]
            except (KeyError, TypeError) as error:
                raise ValueError(f"No qualified notice for {filename}") from error
            notices[filename] = copy_qualified(reference, notice_directory / filename, maximum_bytes=128 * 1024)
    (notice_directory / "imports.json").write_text(
        json.dumps({"imports": inspected, "runtime_sha256": bundled, "notices_sha256": notices},
                   indent=2, sort_keys=True) + "\n", encoding="utf-8")


def stage(output: Path, bin_dir: Path, vendor_archive: Path, arch: str, target: str, name: str,
          publisher: str, publisher_display: str, version: str, mingw_qualification: Path | None = None) -> None:
    rust_targets, vendor_arch, machine = ARCHITECTURES[arch]
    if target not in rust_targets:
        raise ValueError(f"Rust target {target!r} does not match MSIX architecture {arch!r}")
    manifest = render_manifest(name, publisher, publisher_display, version, arch)
    wintun, copied_license = wintun_payload(vendor_archive, vendor_arch, machine)
    output.mkdir()
    incomplete = output / "INCOMPLETE"
    incomplete.touch(exist_ok=False)
    for program in PROGRAMS:
        packaged = output / program
        shutil.copyfile(regular(bin_dir / program), packaged)
        with packaged.open("rb") as stream:
            try:
                pe_matches(stream, machine, dll=False)
            except ValueError as error:
                raise ValueError(f"{program}: {error}") from error
    packaged_dll = output / "wintun.dll"
    packaged_dll.write_bytes(wintun)
    with packaged_dll.open("rb") as stream:
        pe_matches(stream, machine, dll=True)
    assets = output / "Assets"
    assets.mkdir()
    for filename, size in ASSETS.items():
        (assets / filename).write_bytes(logo(size))
    vendor_notice = output / "share/notices/wintun"
    vendor_notice.mkdir(parents=True)
    (vendor_notice / "LICENSE.txt").write_bytes(copied_license)
    (vendor_notice / "UPSTREAM.txt").write_text(
        f"Wintun {WINTUN_VERSION} official prebuilt binary ({vendor_arch})\n"
        f"Archive: {WINTUN_ARCHIVE_URL}\nArchive SHA-256: {WINTUN_ARCHIVE_SHA256}\n",
        encoding="utf-8")
    for license_file in ("LICENSE-APACHE", "LICENSE-MIT"):
        shutil.copyfile(regular(ROOT / license_file), output / license_file)
    if target == GNU_TARGET:
        stage_gnu_runtime(output, mingw_qualification, machine)
    collect_notices(output, target)
    # Publish a complete manifest only after the copied payload and all
    # notices are ready. MakeAppx requires this exact root filename.
    pending_manifest = output / "AppxManifest.pending"
    pending_manifest.write_text(manifest, encoding="utf-8")
    incomplete.unlink()
    try:
        pending_manifest.replace(output / "AppxManifest.xml")
    except OSError:
        incomplete.touch(exist_ok=True)
        raise


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="new MSIX layout directory")
    parser.add_argument("--bin-dir", type=Path, required=True, help="directory with both Windows release executables")
    parser.add_argument("--wintun-archive", type=Path, required=True, help="local official Wintun 0.14.1 ZIP")
    parser.add_argument("--arch", choices=ARCHITECTURES, default="x64")
    parser.add_argument("--target", required=True, help="Rust target used to build both executables")
    parser.add_argument("--mingw-qualification", type=Path, help="matching retained MinGW runtime and notice receipt")
    parser.add_argument("--identity-name", required=True)
    parser.add_argument("--publisher", required=True, help="exact publisher subject used by normal MSIX signing")
    parser.add_argument("--publisher-display-name", required=True)
    parser.add_argument("--version", required=True)
    args = parser.parse_args()
    try:
        stage(args.output, args.bin_dir, args.wintun_archive, args.arch, args.target,
              args.identity_name, args.publisher, args.publisher_display_name, args.version, args.mingw_qualification)
    except (OSError, ValueError, zipfile.BadZipFile, subprocess.SubprocessError) as error:
        parser.exit(1, f"Windows packaging failed: {error}\n")


if __name__ == "__main__":
    main()
