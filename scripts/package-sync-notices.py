#!/usr/bin/env python3
"""Verify the first-party Sync notices in an APK or package a built desktop executable."""
import argparse
from collections import Counter
from pathlib import Path
import re
import sys
from zipfile import BadZipFile, ZIP_DEFLATED, ZipFile

ROOT = Path(__file__).resolve().parents[1]
NAMESPACE = "notices/centeralsync/"


def approved_notices(root):
    manifest = root / "distribution/first-party-notices.txt"
    names = [line.strip() for line in manifest.read_text(encoding="utf-8").splitlines() if line.strip()]
    if not names or len(set(name.lower() for name in names)) != len(names):
        raise ValueError(f"{manifest} must list distinct notice filenames")
    result = {}
    for name in names:
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name):
            raise ValueError(f"Expected a top-level notice filename, got {name!r}")
        path = root / name
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"Missing regular notice file: {path}")
        data = path.read_bytes()
        if not data:
            raise ValueError(f"Empty notice: {path}")
        result[name] = data
    return result


def verify(archive, prefix, notices):
    expected = {prefix + name for name in notices}
    entries = Counter()
    for info in archive.infolist():
        path = info.filename
        folded = path.casefold()
        if folded == prefix[:-1].casefold() or folded.startswith(prefix.casefold()):
            entries[path] += 1
    if entries.get(prefix) == 1:
        del entries[prefix]  # Some ZIP writers include the containing directory.
    if entries != Counter({path: 1 for path in expected}):
        raise ValueError(f"Expected exactly one copy of {sorted(expected)}, found {dict(entries)}")
    for name, data in notices.items():
        if archive.read(prefix + name) != data:
            raise ValueError(f"Notice bytes differ: {prefix}{name}")


def package_desktop(binary, output, notices):
    if binary.name not in ("centeralsync", "centeralsync.exe") or not binary.is_file():
        raise ValueError("Provide the built centeralsync or centeralsync.exe")
    with output.open("x+b") as dest:
        try:
            with ZipFile(dest, "w", compression=ZIP_DEFLATED) as archive:
                archive.write(binary, binary.name)
                for name, data in notices.items():
                    archive.writestr(NAMESPACE + name, data)
            dest.flush()
            with ZipFile(dest) as archive:
                verify(archive, NAMESPACE, notices)
        except BaseException:
            dest.close()
            output.unlink()
            raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    verify_apk = commands.add_parser("verify-apk", help="check a final standalone Sync or Main APK")
    verify_apk.add_argument("apk", type=Path)
    desktop = commands.add_parser(
        "package-desktop", help="write a first-party-only ZIP; see package-linux.py for a Linux release",
    )
    desktop.add_argument("executable", type=Path)
    desktop.add_argument("output", type=Path)
    args = parser.parse_args()
    notices = approved_notices(ROOT)
    if args.command == "verify-apk":
        with ZipFile(args.apk) as archive:
            verify(archive, "assets/" + NAMESPACE, notices)
    else:
        package_desktop(args.executable, args.output, notices)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, BadZipFile) as exc:
        sys.exit(f"error: {exc}")
