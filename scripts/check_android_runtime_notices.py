#!/usr/bin/env python3
"""Stage notices from resolved Android AARs/JARs and verify their exact APK entries."""

from __future__ import annotations

import argparse
from collections import Counter
import hashlib
from io import BytesIO
import json
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import sys
import tempfile
from urllib.parse import urlsplit
from zipfile import BadZipFile, ZipFile

NAMESPACE = "legal/android-runtime"
APK_PREFIX = "assets/" + NAMESPACE + "/"
SCHEMA = "centeral.android-runtime-notices.v1"
LICENSE = re.compile(r"^(?:LICEN[CS]E|COPYING|UNLICENSE|AL2\.0|LGPL2\.1)(?:$|[ ._-])", re.I)
ATTRIBUTION = re.compile(r"^(?:NOTICE|COPYRIGHT|AUTHORS|PATENTS|THIRD[-_ ]PARTY)(?:$|[ ._-])", re.I)
COORDINATE = re.compile(r"[\w.-]+:[\w.-]+:[\w.+-]+", re.ASCII)
CHECKSUM = re.compile(r"[0-9a-f]{64}")
FIRST_PARTY_CLIENT = "com.smallthingz.mysync:mysync-android-client:0.1.0"
FIRST_PARTY_LICENSE = "META-INF/MYSYNC-LICENSE"


def digest(data):
    return hashlib.sha256(data).hexdigest()


def json_bytes(data):
    return (json.dumps(data, indent=2, sort_keys=True) + "\n").encode()


def read_file(path):
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError(f"Expected a regular non-symlink file: {path}")
    data = path.read_bytes()
    if not data:
        raise ValueError(f"Empty file: {path}")
    return data


def relative_path(value):
    path = PurePosixPath(value)
    if (not path.parts or path.is_absolute() or ".." in path.parts or "\\" in value
        or ":" in value or path.as_posix() != value or any(ord(ch) < 32 for ch in value)):
        raise ValueError(f"Invalid relative path: {value!r}")
    return path


def upstream_url(value):
    parts = urlsplit(value)
    if (parts.scheme != "https" or not parts.hostname or parts.username is not None
        or parts.password is not None or parts.query not in ("", "format=TEXT") or parts.fragment):
        raise ValueError(f"Expected a public upstream source URL: {parts.hostname}")
    return value


def archive_notices(source, prefix="", depth=0):
    """AAR top-level META-INF and nested JARs both carry upstream attribution."""
    if depth > 8:
        raise ValueError("Notice archive nesting exceeds eight levels")
    with ZipFile(source) as archive:
        members = archive.infolist()
        if len({entry.filename for entry in members}) != len(members):
            raise ValueError(f"Archive has duplicate entries: {prefix or 'root'}")
        for entry in members:
            if entry.is_dir():
                continue
            name = relative_path(entry.filename)
            location = prefix + name.as_posix()
            if name.suffix.lower() == ".jar":
                yield from archive_notices(BytesIO(archive.read(entry)), location + "!", depth + 1)
            elif LICENSE.match(name.name) or ATTRIBUTION.match(name.name) or any(
                directory.casefold() in ("licenses", "licences") for directory in name.parts[:-1]
            ):
                text = archive.read(entry)
                if not text.strip():
                    raise ValueError(f"Blank notice: {location}")
                yield location, text, bool(LICENSE.match(name.name)) or any(
                    directory.casefold() in ("licenses", "licences") for directory in name.parts[:-1]
                )


def first_party_client_notice(artifact, expected_license):
    """The local AAR is first-party only, with no bundled native/foreign class or JAR."""
    with ZipFile(BytesIO(artifact)) as aar:
        names = [entry.filename for entry in aar.infolist() if not entry.is_dir()]
        if names.count("classes.jar") != 1 or any(
            name != "classes.jar" and (name.endswith((".jar", ".so", ".dex", ".class")) or name.startswith(("jni/", "libs/")))
            for name in names
        ):
            raise ValueError("MySync client AAR contains a foreign code or native payload")
        with ZipFile(BytesIO(aar.read("classes.jar"))) as classes:
            members = [entry.filename for entry in classes.infolist() if not entry.is_dir()]
            if len(set(members)) != len(members) or members.count(FIRST_PARTY_LICENSE) != 1:
                raise ValueError("MySync client AAR has missing or duplicate embedded MIT text")
            if not any(name.endswith(".class") for name in members) or any(
                name.endswith((".jar", ".so", ".dex")) or
                (name.endswith(".class") and not name.startswith("com/smallthingz/mysync/client/"))
                for name in members
            ):
                raise ValueError("MySync client AAR contains foreign code or no client classes")
            actual = classes.read(FIRST_PARTY_LICENSE)
            if actual != expected_license:
                raise ValueError("MySync client AAR embedded MIT text differs from its source license")
            return "classes.jar!" + FIRST_PARTY_LICENSE, actual, True


def collect(catalog_path, artifacts, variant, application_id, first_party_client=None):
    if (not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", variant)
        or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)+", application_id)):
        raise ValueError("Expected an Android variant name and application ID")
    catalog = json.loads(read_file(catalog_path))
    if catalog["format"] != 1:
        raise ValueError("Unsupported Android runtime catalog")
    review_required = set(catalog.get("requires_version_catalog", ()))
    files = {}
    components = []
    seen = set()
    gaps = []
    client_seen = False
    if first_party_client is not None:
        client_path, client_checksum, client_license = first_party_client
        if (not client_path.is_absolute() or client_path.resolve() != client_path or
            not client_license.is_absolute() or client_license.resolve() != client_license or
            not CHECKSUM.fullmatch(client_checksum)):
            raise ValueError("Expected the exact direct MySync client AAR path, SHA-256 and source license")

    def add_text(data, source):
        checksum = digest(data)
        name = f"texts/{checksum}.txt"
        files[name] = data
        return {"path": name, "sha256": checksum, "bytes": len(data), "source": source}

    # Gradle can report the same resolved archive through more than one variant.
    unique_artifacts = dict.fromkeys(artifacts)
    for coordinate, path in sorted(unique_artifacts, key=lambda row: (row[0], row[1].name)):
        key = (coordinate, path.name)
        if (not COORDINATE.fullmatch(coordinate) or key in seen
            or not re.fullmatch(r"[\w.+-]+\.(aar|jar)", path.name, re.ASCII)):
            raise ValueError(f"Invalid or duplicate resolved runtime artifact: {coordinate}, {path}")
        seen.add(key)
        artifact = read_file(path)
        checksum = digest(artifact)
        client_notice = None
        if coordinate == FIRST_PARTY_CLIENT:
            if first_party_client is None or path != client_path or checksum != client_checksum or client_seen:
                raise ValueError("Unqualified MySync client AAR identity or SHA-256")
            client_seen = True
            client_notice = first_party_client_notice(artifact, read_file(client_license))
        embedded = list(archive_notices(BytesIO(artifact)))
        if client_notice is not None:
            embedded.append(client_notice)
        references = [add_text(data, {"archive_entry": location}) for location, data, _ in embedded]
        supplement = catalog["artifacts"].get(coordinate, {}).get(path.name)
        if supplement is not None:
            if supplement["sha256"] != checksum:
                raise ValueError(f"Android runtime catalog checksum mismatch: {coordinate}, {path.name}")
            if not supplement["files"] or not supplement["evidence"]:
                raise ValueError(f"Incomplete source provenance: {coordinate}")
            for evidence in supplement["evidence"]:
                upstream_url(evidence["url"])
                if not CHECKSUM.fullmatch(evidence["sha256"]):
                    raise ValueError(f"Invalid source provenance digest: {coordinate}")
            for reference in supplement["files"]:
                entry = catalog["texts"][reference]
                relative = relative_path(entry["path"])
                source_path = catalog_path.parent / relative
                if not source_path.resolve().is_relative_to(catalog_path.parent.resolve()):
                    raise ValueError(f"Catalog text outside catalog directory: {relative}")
                data = read_file(source_path)
                if not data.strip() or digest(data) != entry["sha256"]:
                    raise ValueError(f"Android runtime catalog text changed: {relative}")
                references.append(add_text(data, {"upstream_url": upstream_url(entry["url"]), "name": relative.name}))
        if supplement is None and (coordinate.rsplit(":", 1)[0] in review_required or
                                  not any(is_license for _, _, is_license in embedded)):
            gaps.append(f"{coordinate} {path.name} sha256={checksum}")
            continue
        components.append({
            "coordinate": coordinate,
            "artifact": path.name,
            "artifact_sha256": checksum,
            "notices": sorted(references, key=lambda item: json_bytes(item)),
            **({"source_evidence": supplement["evidence"]} if supplement is not None else {}),
        })
    if first_party_client is not None and not client_seen:
        raise ValueError("Qualified MySync client AAR is not in the resolved runtime artifacts")
    if gaps:
        raise ValueError("Resolved runtime artifacts lack license text or a pinned supplement:\n" + "\n".join(gaps))
    if not components:
        raise ValueError("No resolved external Android runtime artifacts")
    files["manifest.json"] = json_bytes({
        "format": SCHEMA,
        "variant": variant,
        "application_id": application_id,
        "artifacts": components,
    })
    return files


def stage(assets, files):
    output = assets / NAMESPACE
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".android-runtime-", dir=output.parent) as directory:
        staged = Path(directory) / "notices"
        for name, data in files.items():
            path = staged / relative_path(name)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        if output.exists():
            shutil.rmtree(output)
        staged.rename(output)


def verify_apk(apk, assets):
    """Compare the entire APK namespace with independently generated variant assets."""
    root = assets / NAMESPACE
    manifest_bytes = read_file(root / "manifest.json")
    manifest = json.loads(manifest_bytes)
    if manifest["format"] != SCHEMA or not manifest["artifacts"]:
        raise ValueError("Invalid expected Android runtime notice manifest")
    expected = {"manifest.json": manifest_bytes}
    for artifact in manifest["artifacts"]:
        for notice in artifact["notices"]:
            name = notice["path"]
            if (not CHECKSUM.fullmatch(notice["sha256"]) or
                name != f'texts/{notice["sha256"]}.txt'):
                raise ValueError(f"Invalid indexed notice path: {name}")
            if name not in expected:
                content = read_file(root / name)
                if digest(content) != notice["sha256"] or len(content) != notice["bytes"]:
                    raise ValueError(f"Staged runtime notice differs from manifest: {name}")
                expected[name] = content
    if {path.relative_to(root).as_posix() for path in root.rglob("*") if not path.is_dir()} != expected.keys():
        raise ValueError("Staged runtime notice entries differ from manifest")
    with ZipFile(apk) as archive:
        names = [entry.filename for entry in archive.infolist() if not entry.is_dir()]
        folded = APK_PREFIX.casefold()
        runtime = Counter(name for name in names if name.casefold().startswith(folded)
                          or name.casefold() == folded[:-1])
        if runtime != Counter(APK_PREFIX + name for name in expected):
            raise ValueError("APK Android runtime notice entries differ from the variant assets")
        for name, source in expected.items():
            if archive.read(APK_PREFIX + name) != source:
                raise ValueError(f"APK Android runtime notice bytes differ: {name}")
    return len(manifest["artifacts"]), len(expected) - 1


def main():
    args = argparse.ArgumentParser(description=__doc__)
    commands = args.add_subparsers(dest="command", required=True)
    generate = commands.add_parser("stage")
    generate.add_argument("--catalog", type=Path, required=True)
    generate.add_argument("--artifacts", type=Path, required=True)
    generate.add_argument("--variant", required=True)
    generate.add_argument("--application-id", required=True)
    generate.add_argument("--assets", type=Path, required=True)
    generate.add_argument("--mysync-client", nargs=3, metavar=("AAR", "SHA256", "LICENSE"))
    verify = commands.add_parser("verify")
    verify.add_argument("apk", type=Path)
    verify.add_argument("--assets", type=Path, required=True)
    parsed = args.parse_args()
    if parsed.command == "stage":
        rows = json.loads(read_file(parsed.artifacts))
        artifacts = [(row["coordinate"], Path(row["file"])) for row in rows]
        client = parsed.mysync_client
        first_party = (Path(client[0]), client[1], Path(client[2])) if client else None
        stage(parsed.assets, collect(parsed.catalog, artifacts, parsed.variant, parsed.application_id, first_party))
    else:
        count, texts = verify_apk(parsed.apk, parsed.assets)
        print(f"{parsed.apk.name}: {count} runtime artifacts, {texts} exact notice texts")


if __name__ == "__main__":
    try:
        main()
    except (BadZipFile, KeyError, OSError, ValueError) as exc:
        sys.exit(f"error: {exc}")
