# SPDX-License-Identifier: Apache-2.0
import gzip, hashlib, pathlib, subprocess, sys, tarfile, io
if not __debug__:
    raise RuntimeError("Verification requires normal Python mode")
files = {'.PKGINFO','usr/bin/centeral-qt','usr/share/applications/central-status.desktop'}
files.update('usr/share/licenses/smallthingz.central-status/'+x
    for x in ['LICENSE','LICENSE.txt','LICENSE-myted','MyVid-MIT.txt'])
dirs = {str(p) for f in files for p in pathlib.Path(f).parents if str(p)!='.'}
raw = subprocess.check_output(['zstd','-dc',sys.argv[1]])
with tarfile.open(fileobj=io.BytesIO(raw)) as t:
    names = t.getnames()
    assert len(set(names)) == len(names) and set(names)==files|dirs|{'.MTREE'}
    manifest = gzip.decompress(t.extractfile('.MTREE').read()).decode().splitlines()
    records = {}
    for line in manifest:
        if not line.startswith('./'): continue
        name,*fields = line.split()
        assert name[2:] not in records
        records[name[2:]] = dict(field.split('=',1) for field in fields)
    assert set(records)==files|dirs
    for m in t:
        assert m.uid==m.gid==0
        assert m.mode==(0o755 if m.name in dirs or m.name=='usr/bin/centeral-qt' else 0o644)
        if m.name=='.MTREE': continue
        entry=records[m.name]
        assert entry['uid']==entry['gid']=='0' and int(entry['mode'],8)==m.mode
        if m.name in dirs:
            assert m.isdir() and entry['type']=='dir'
            continue
        assert m.isfile() and entry['type']=='file' and int(entry['size'])==m.size
        digest=hashlib.sha256(t.extractfile(m).read()).hexdigest()
        assert entry['sha256digest']==digest
        print(digest,m.name)
print('PASS exact member list, ownership, modes, sizes and .MTREE hashes')
