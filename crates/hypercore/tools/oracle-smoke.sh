#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
CRATE_ROOT=$(dirname "$SCRIPT_DIR")
cd "$CRATE_ROOT"

ROOT=$(mktemp -d "${TMPDIR:-/tmp}/hypercore-oracle-smoke.XXXXXX")
trap 'rm -rf "$ROOT"' EXIT
OUT="$ROOT/out.jsonl"
KEY=$(printf '11%.0s' {1..32})
DKEY=$(printf '22%.0s' {1..32})
SEED=$(printf 'aa%.0s' {1..32})

cat <<JSON | node tools/js-oracle.js >"$OUT"
{"id":1,"op":"versions"}
{"id":2,"op":"storage.open","path":"$ROOT/store"}
{"id":3,"op":"storage.setSeed","handle":"storage1","seed":"$SEED","overwrite":true}
{"id":4,"op":"storage.getSeed","handle":"storage1"}
{"id":5,"op":"storage.createCore","handle":"storage1","key":"$KEY","discoveryKey":"$DKEY"}
{"id":6,"op":"storage.hasCore","handle":"storage1","discoveryKey":"$DKEY"}
{"id":7,"op":"storage.createSession","handle":"storageCore2","name":"branch"}
{"id":8,"op":"storage.read","handle":"storageCore3","items":[["dependency"],["sessions"],["head"]]}
{"id":9,"op":"storage.setDefaultDiscoveryKey","handle":"storage1","discoveryKey":"$DKEY","overwrite":true}
{"id":10,"op":"storage.getDefaultDiscoveryKey","handle":"storage1"}
{"id":11,"op":"storage.discoveryKeys","handle":"storage1"}
JSON

python3 - "$OUT" "$KEY" "$DKEY" "$SEED" <<'PY'
import json, sys
path, key, dkey, seed = sys.argv[1:]
rows = [json.loads(line) for line in open(path, encoding='utf-8') if line.strip()]
by_id = {row['id']: row for row in rows}
for ident in range(1, 12):
    assert by_id[ident]['ok'], by_id[ident]
versions = by_id[1]['result']
assert versions == {
    'hypercore': '11.35.4',
    'storage': '3.2.1',
    'rocksdbNative': '3.17.4',
    'protomux': '3.11.0',
    'secretStream': '6.9.1',
}, versions
assert by_id[4]['result'] == {'hex': seed}
created = by_id[5]['result']['core']
assert created['corePointer'] == 0 and created['dataPointer'] == 0 and created['dependencies'] == [], created
assert by_id[6]['result'] is True
session = by_id[7]['result']['core']
assert session['corePointer'] == 0 and session['dataPointer'] == 1, session
assert session['dependencies'] == [{'dataPointer': 0, 'length': 0}], session
read = by_id[8]['result']
assert read['dependency:'] == {'dataPointer': 0, 'length': 0}, read
assert read['sessions:'] == [{'name': 'branch', 'dataPointer': 1}], read
assert read['head:'] is None, read
assert by_id[10]['result'] == {'hex': dkey}
assert by_id[11]['result'] == [{'hex': dkey}]
print('oracle smoke: ok')
PY
