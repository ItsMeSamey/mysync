#!/usr/bin/env python3
"""Generate private Linux host registration files; never install them into a browser."""
import argparse
import json
import os
from pathlib import Path
import re
import shlex

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--extension-id', required=True)
parser.add_argument('--binary', type=Path, required=True)
parser.add_argument('--output', type=Path, required=True, help='A NEW private output directory, not a browser directory')
a = parser.parse_args()
if not re.fullmatch('[a-p]{32}', a.extension_id):
    parser.error('extension ID must contain 32 lowercase a-p characters')
binary = a.binary.resolve(strict=True)
if not binary.is_file() or not os.access(binary, os.X_OK):
    parser.error('binary must be an existing qualified executable')
output = a.output.absolute()
output.mkdir(mode=0o700, parents=False, exist_ok=False)
launcher = output / 'reference-settings-host'
launcher.write_text('#!/bin/sh\nexport CENTERAL_REFERENCE_EXTENSION_ID=' + shlex.quote(a.extension_id)
                    + '\nexec ' + shlex.quote(str(binary)) + ' "$@"\n')
launcher.chmod(0o700)
manifest = {
    'name': 'com.smallthingz.centeral.reference_settings',
    'description': 'Centeral owned reference settings adapter',
    'path': str(launcher), 'type': 'stdio',
    'allowed_origins': [f'chrome-extension://{a.extension_id}/'],
}
(output / 'com.smallthingz.centeral.reference_settings.json').write_text(json.dumps(manifest, indent=2) + '\n')
print('Prepared private host files only. No browser installation or Provider connection performed.')
