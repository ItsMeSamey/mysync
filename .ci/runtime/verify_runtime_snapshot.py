"""Exact snapshot verification, with explicit generated-output allowances."""
import hashlib
import json
import os
from pathlib import Path, PurePosixPath

GENERATED = {"build", ".git"}
for project in ("centeral", "centeralssh", "centeralsync"):
    GENERATED.update(project + "/android/" + name for name in
                     (".gradle", ".kotlin", "build", "app/build"))
GENERATED.update({"centeral/android/app/src/main/jniLibs",
                  "centeral/.tmp/quality-20261006"})

def safe_relative(name):
    path = PurePosixPath(name)
    if not name or path.is_absolute() or ".." in path.parts or "\\" in name or str(path) != name:
        raise RuntimeError("invalid manifest path: " + name)
    return Path(*path.parts)

def verify(root, expected_manifest_sha=None):
    root = Path(root)
    raw = (root / "source-snapshot.json").read_bytes()
    fingerprint = hashlib.sha256(raw).hexdigest()
    if expected_manifest_sha and fingerprint != expected_manifest_sha:
        raise RuntimeError("source manifest changed")
    manifest = json.loads(raw)
    expected = {"source-snapshot.json", ".snapshot-isolated"}
    for entry in manifest["files"] + manifest["auxiliary_files"]:
        relative = safe_relative(entry["path"])
        path = root / relative
        if any((root / part).is_symlink() for part in (relative, *relative.parents)):
            raise RuntimeError("symlink in source input: " + str(relative))
        if not path.is_file():
            raise RuntimeError("missing source input: " + str(relative))
        data = path.read_bytes()
        if len(data) != entry["bytes"] or hashlib.sha256(data).hexdigest() != entry["sha256"]:
            raise RuntimeError("source snapshot differs: " + str(relative))
        if entry["path"] in expected:
            raise RuntimeError("duplicate manifest path")
        expected.add(entry["path"])
    for directory, children, files in os.walk(root):
        relative_dir = Path(directory).relative_to(root)
        for name in list(children):
            relative = (relative_dir / name).as_posix()
            child = Path(directory) / name
            if child.is_symlink():
                raise RuntimeError("symlink directory in snapshot: " + relative)
            if relative in GENERATED:
                children.remove(name)
        for name in files:
            relative = (relative_dir / name).as_posix()
            if relative not in expected:
                raise RuntimeError("unreviewed file in snapshot: " + relative)
    return {"manifest_sha256": fingerprint, "verified_files": len(expected),
            "projects": manifest["projects"]}

if __name__ == "__main__":
    print(json.dumps(verify(Path(".")), sort_keys=True))

