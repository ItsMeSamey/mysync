"""Copy the fixed desktop notice set and validate notices inside Android APKs."""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import stat
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parent

# Paths are fixed here so packaging never copies a source/cache directory tree.
_PROCESS_WRAP_NOTICES = (
    ("../centeralssh/crates/process-wrap/LICENSE-MIT", "process-wrap/LICENSE-MIT"),
    ("../centeralssh/crates/process-wrap/LICENSE-APACHE", "process-wrap/LICENSE-APACHE"),
)
_SSH_DESKTOP_NOTICES = (
    ("../centeralssh/LICENSE", "LICENSE"),
    ("../centeralssh/NOTICE", "NOTICE"),
    ("../centeralssh/THIRD_PARTY_LICENSES.md", "THIRD_PARTY_LICENSES.md"),
    ("assets/OFL-SpaceGrotesk.txt", "fonts/OFL-SpaceGrotesk.txt"),
) + _PROCESS_WRAP_NOTICES
_DESKTOP_NOTICES = (
    ("LICENSE", "LICENSE"),
    ("NOTICE", "NOTICE"),
    ("THIRD_PARTY_LICENSES.md", "THIRD_PARTY_LICENSES.md"),
    ("crates/peeroxide/THIRD_PARTY_NOTICES", "peeroxide/THIRD_PARTY_NOTICES"),
    ("android/app/src/main/assets/third_party/endpoint_dns/THIRD_PARTY_NOTICES",
     "endpoint-dns/THIRD_PARTY_NOTICES"),
    ("assets/OFL-SpaceGrotesk.txt", "fonts/OFL-SpaceGrotesk.txt"),
    ("crates/vendor/windows-capture/LICENCE", "windows-capture/LICENCE"),
    ("crates/vendor/enigo/LICENSE", "enigo/LICENSE"),
    ("crates/vendor/screencapturekit/LICENSE-MIT", "screencapturekit/LICENSE-MIT"),
    ("crates/vendor/screencapturekit/LICENSE-APACHE", "screencapturekit/LICENSE-APACHE"),
    ("crates/vendor/vte/LICENSE-MIT", "vte/LICENSE-MIT"),
    ("crates/vendor/vte/LICENSE-APACHE", "vte/LICENSE-APACHE"),
    ("crates/vendor/vte/CENTERAL-PATCH.md", "vte/CENTERAL-PATCH.md"),
    ("third_party/openh264/UPSTREAM-LICENSE", "openh264/UPSTREAM-LICENSE"),
    ("third_party/openh264/WRAPPER-README.md", "openh264/WRAPPER-README.md"),
    ("third_party/accessibility/accesskit/LICENSE-APACHE", "accessibility/accesskit/LICENSE-APACHE"),
    ("third_party/accessibility/accesskit/LICENSE-MIT", "accessibility/accesskit/LICENSE-MIT"),
    ("third_party/accessibility/accesskit/LICENSE.chromium", "accessibility/accesskit/LICENSE.chromium"),
    ("third_party/accessibility/atspi/LICENSE-APACHE2.txt", "accessibility/atspi/LICENSE-APACHE2.txt"),
    ("third_party/accessibility/atspi/LICENSE-MIT.txt", "accessibility/atspi/LICENSE-MIT.txt"),
    ("third_party/accessibility/phf/LICENSE", "accessibility/phf/LICENSE"),
    ("third_party/accessibility/zbus-lockstep/LICENSE-MIT", "accessibility/zbus-lockstep/LICENSE-MIT"),
    ("third_party/accessibility/zbus_xml/LICENSE", "accessibility/zbus_xml/LICENSE"),
) + _PROCESS_WRAP_NOTICES


def _absolute(path: Path) -> Path:
    # Normalize relative paths without resolving (and concealing) symlinks.
    return Path(os.path.abspath(os.fspath(path)))


def _directory(path: Path, *, create: bool = False) -> Path:
    """Check every directory component; only create missing directories."""
    path = _absolute(path)
    current = Path(path.anchor)
    for component in path.parts[1:]:
        current /= component
        try:
            metadata = current.lstat()
        except FileNotFoundError:
            if not create:
                raise
            try:
                current.mkdir()
            except FileExistsError:
                pass
            metadata = current.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISDIR(metadata.st_mode):
            raise ValueError(f"Expected a real directory, not a symlink: {current}")
    return path


def _regular_file(path: Path) -> Path:
    path = _absolute(path)
    _directory(path.parent)
    metadata = path.lstat()
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise ValueError(f"Expected a regular file, not a symlink: {path}")
    return path


def _read_regular(path: Path) -> bytes:
    path = _regular_file(path)
    flags = os.O_RDONLY | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise ValueError(f"Expected a regular file: {path}")
        with os.fdopen(descriptor, "rb") as stream:
            descriptor = -1
            return stream.read()
    finally:
        if descriptor != -1:
            os.close(descriptor)


def _check_output_file(path: Path) -> None:
    try:
        metadata = path.lstat()
    except FileNotFoundError:
        return
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise ValueError(f"Refusing non-regular notice destination: {path}")


def _write_notice(path: Path, content: bytes) -> None:
    """Replace one fixed notice atomically, leaving other files untouched."""
    _directory(path.parent, create=True)
    _check_output_file(path)
    temporary: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="wb", prefix=f".{path.name}.", suffix=".tmp",
            dir=path.parent, delete=False,
        ) as stream:
            temporary = Path(stream.name)
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        temporary.chmod(0o644)
        # Recheck immediately before replacement; never follow a notice symlink.
        _directory(path.parent)
        _check_output_file(path)
        os.replace(temporary, path)
        temporary = None
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def copy_desktop_notices(artifact: Path) -> Path:
    """Place byte-exact notices beside an existing main desktop executable."""
    return _copy_notices(artifact, _DESKTOP_NOTICES)


def dependency_notice_collector():
    """Load the shared Rust notice collector without running its Linux entry point."""
    spec = importlib.util.spec_from_file_location(
        "centeral_dependency_notices", ROOT / "scripts/package-linux.py")
    if spec is None or spec.loader is None:
        raise ValueError("Dependency notice collector is unavailable")
    collector = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(collector)
    return collector


def copy_resolved_desktop_notices(artifact: Path, metadata: dict) -> Path:
    """Supplement fixed notices with actual licenses for this target/feature graph."""
    artifact = _regular_file(artifact)
    collector = dependency_notice_collector()
    # Resolve every required license before changing a previously packaged sidecar.
    # This reuses the collector only, never its Linux build or install entry point.
    with tempfile.TemporaryDirectory(prefix=".dependency-notices-", dir=artifact.parent) as temporary:
        staged = Path(temporary)
        collector.package_dependency_notices(metadata, staged, root_packages=("centeral",))
        index = json.loads((staged / "share/dependency-notices.json").read_text())
        rows = [entry for package in index for entry in package["files"]]
        contents = [(entry["path"], _read_regular(staged / entry["path"])) for entry in rows]
        contents.append(("share/dependency-notices.json",
                         _read_regular(staged / "share/dependency-notices.json")))
        directory = copy_desktop_notices(artifact)
        for relative, content in contents:
            _write_notice(directory / relative, content)
            if _read_regular(directory / relative) != content:
                raise ValueError(f"Packaged dependency notice differs: {relative}")
    return directory


def copy_ssh_desktop_notices(artifact: Path) -> Path:
    """Place the managed-shell desktop notice set beside its executable."""
    return _copy_notices(artifact, _SSH_DESKTOP_NOTICES)


def _copy_notices(artifact: Path, sources: tuple[tuple[str, str], ...]) -> Path:
    artifact = _regular_file(artifact)
    # Validate and read the complete source set before creating any output.
    notices = [(relative, _read_regular(ROOT / source))
               for source, relative in sources]
    directory = artifact.with_name(artifact.name + ".notices")
    _directory(directory, create=True)
    # Reject unexpected destination types before replacing the first file.
    for relative, _ in notices:
        output = directory / relative
        _directory(output.parent, create=True)
        _check_output_file(output)
    for relative, content in notices:
        _write_notice(directory / relative, content)
    for relative, content in notices:
        if _read_regular(directory / relative) != content:
            raise ValueError(f"Packaged notice differs from its source: {relative}")
    return directory


def desktop_notice_manifest(directory: Path) -> dict[str, dict[str, str | int]]:
    """Describe the fixed notice set; unrelated files are neither read nor changed."""
    directory = _directory(directory)
    manifest = {}
    for _, relative in _DESKTOP_NOTICES:
        content = _read_regular(directory / relative)
        manifest[relative] = {
            "sha256": hashlib.sha256(content).hexdigest(),
            "bytes": len(content),
        }
    return manifest


def validate_android_notices(apk: zipfile.ZipFile) -> None:
    """Require exactly one byte-identical copy of each shipped Android notice."""
    assets = ROOT / "android/app/src/main/assets"
    expected = {
        "assets/notices/centeral/LICENSE": ROOT / "LICENSE",
        "assets/notices/centeral/NOTICE": ROOT / "NOTICE",
        "assets/third_party/NOTICE.txt": assets / "third_party/NOTICE.txt",
        "assets/third_party/peeroxide/THIRD_PARTY_NOTICES":
            ROOT / "crates/peeroxide/THIRD_PARTY_NOTICES",
        "assets/third_party/endpoint_dns/THIRD_PARTY_NOTICES":
            assets / "third_party/endpoint_dns/THIRD_PARTY_NOTICES",
        "assets/third_party/material_icons/LICENSE.txt":
            assets / "third_party/material_icons/LICENSE.txt",
        "assets/third_party/material_icons/NOTICE.txt":
            assets / "third_party/material_icons/NOTICE.txt",
    }
    entries = apk.infolist()
    if any(entry.filename.startswith("assets/xterm/") and not entry.is_dir() for entry in entries):
        expected["assets/xterm/LICENSE"] = ROOT.parent / "centeralssh/android/app/src/main/assets/xterm/LICENSE"
    for name, source in expected.items():
        matches = [entry for entry in entries if entry.filename == name]
        if len(matches) != 1:
            raise ValueError(
                f"APK must contain exactly one {name}; found {len(matches)}"
            )
        if apk.read(matches[0]) != _read_regular(source):
            raise ValueError(f"APK notice differs from its source: {name}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifacts", metavar="ARTIFACT", type=Path, nargs="+")
    args = parser.parse_args()
    for artifact in args.artifacts:
        directory = copy_desktop_notices(artifact)
        print(json.dumps({
            "artifact": str(_absolute(artifact)),
            "notices": str(directory),
            "manifest": desktop_notice_manifest(directory),
        }, sort_keys=True))


if __name__ == "__main__":
    main()
