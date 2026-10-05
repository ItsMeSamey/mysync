#!/usr/bin/env python3
"""Verify the source manifest before CI or before isolated branch publication."""
import hashlib
import json
import os
from pathlib import Path, PurePosixPath

root = Path('.')
manifest = json.loads((root / 'source-snapshot.json').read_text(encoding='utf-8'))
expected = {'source-snapshot.json', '.snapshot-isolated'}
for entry in manifest['files'] + manifest['auxiliary_files']:
    relative = PurePosixPath(entry['path'])
    if relative.is_absolute() or '..' in relative.parts or '\\' in entry['path']:
        raise SystemExit('Invalid snapshot path')
    path = root / Path(*relative.parts)
    if path.is_symlink() or not path.is_file():
        raise SystemExit(f'Missing/non-regular source input: {relative}')
    data = path.read_bytes()
    if len(data) != entry['bytes'] or hashlib.sha256(data).hexdigest() != entry['sha256']:
        raise SystemExit(f'Source snapshot differs: {relative}')
    expected.add(str(relative))
# Only Git metadata and the designated build output may be added after capture.
for directory, children, files in os.walk(root):
    if Path(directory) == root:
        children[:] = [name for name in children if name not in {'.git', 'build'}]
    for name in children:
        if (Path(directory) / name).is_symlink():
            raise SystemExit('Symlink directory in snapshot')
    for name in files:
        relative = (Path(directory) / name).as_posix().removeprefix('./')
        if relative not in expected:
            raise SystemExit(f'Unreviewed file in snapshot: {relative}')
print(json.dumps({'verified_files': len(expected), 'source_heads': manifest['projects']}, sort_keys=True))
