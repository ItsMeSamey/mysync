# SPDX-License-Identifier: MIT
"""Pack independently approved runtime ELFs and the exact production notices.
Read-only inputs, new output only. No provider launch, unit or install scripts.
"""
from pathlib import Path
import gzip, hashlib, io, json, os, subprocess, sys, tarfile, time
if not __debug__:
    raise RuntimeError("Verification requires normal Python mode")
release, grants, output = map(Path,sys.argv[1:])
package='smallthingz.central-runtime'
pins={
    'centeral-provider':'011d8f883f5a634d79c56a20b1174f708765968253911515e4e4e7e665ad9cd5',
    'centeral-ui-host':'b2c40a333b80d41e006810583fab02a687cef5b0cf193bba8e1f9fe8bc92979a'}
proof={
    'share/LICENSE':'3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986',
    'share/NOTICE':'0e74d2c8329fcc55da391083266ed8bbe12f4d2eb37a0a1d9b7df7e5dcc0cd32',
    'share/THIRD_PARTY_LICENSES.md':'2ee2342ed8a0abfdf24459e360c157dc96412c20316230d50a33c77f87cad543',
    'share/dependency-notices.json':'c8438f728970cad6d09484298909c65b9ddcddb2d5fddee639a031757741cb8c'}
def digest(blob):
    return hashlib.sha256(blob).hexdigest()
def read(root,name,pin):
    path=root/name
    assert path.is_file() and path.resolve()==path.absolute() and path.resolve().is_relative_to(root.resolve())
    blob=path.read_bytes()
    assert digest(blob)==pin, name
    return blob
index='share/dependency-notices.json'
notices=json.loads(read(grants,index,proof[index]))
assert len(notices)==187
for notice in notices:
    assert notice['files']
    for row in notice['files']:
        key=row['path']
        assert key.startswith('share/dependency-notices/') and key not in proof
        proof[key]=row['sha256']
assert len(proof)==356
assert {str(p.relative_to(grants)) for p in grants.rglob('*') if not p.is_dir()}==set(proof)
files={'usr/bin/'+name:read(release,name,pin) for name,pin in pins.items()}
files.update({'usr/share/licenses/'+package+'/'+name:read(grants,name,pin) for name,pin in proof.items()})
stamp=int(time.time())
# Exact historical GPL release bytes/notice hashes are not relicensed by this source update.
files['.PKGINFO']=f"""pkgname = {package}
pkgbase = {package}
pkgver = 0.1.0-1
pkgdesc = Central local provider and read-only status adapter (manual activation)
builddate = {stamp}
packager = Local preview
size = {sum(map(len,files.values()))}
arch = x86_64
license = GPL-3.0-only
depend = glibc
depend = libgcc
conflict = smallthingz.centeral
""".encode()
dirs={str(p) for name in files for p in Path(name).parents if str(p)!='.'}
expected={name:digest(data) for name,data in files.items()}
def archive():
    b=io.BytesIO()
    with tarfile.open(fileobj=b,mode='w',format=tarfile.PAX_FORMAT) as tar:
        for name in sorted(dirs|files.keys()):
            info=tarfile.TarInfo(name)
            info.mtime=stamp
            info.uname=info.gname='root'
            info.mode=0o755 if name in dirs or name.startswith('usr/bin/') else 0o644
            if name in dirs:
                info.type=tarfile.DIRTYPE
                tar.addfile(info)
            else:
                info.size=len(files[name])
                tar.addfile(info,io.BytesIO(files[name]))
    return b.getvalue()
def run(args,data):
    return subprocess.run(args,input=data,stdout=subprocess.PIPE,check=True).stdout
mtree=run(['/usr/bin/bsdtar','-cf','-','--format=mtree','--options=!all,type,uid,gid,mode,time,size,sha256','@-'],archive())
files['.MTREE']=gzip.compress(mtree,mtime=0)
blob=run(['/usr/bin/zstd','-T1','-q','-3','-c'],archive())
with tarfile.open(fileobj=io.BytesIO(run(['/usr/bin/zstd','-dc'],blob))) as t:
    assert len(t.getnames())==len(files)+len(dirs) and set(t.getnames())==dirs|files.keys()
    for entry in t:
        assert entry.uid==entry.gid==0
        assert entry.mode==(0o755 if entry.name in dirs or entry.name.startswith('usr/bin/') else 0o644)
        if entry.name in dirs:
            assert entry.isdir()
        else:
            assert entry.isfile() and digest(t.extractfile(entry).read())==digest(files[entry.name])
    lines=gzip.decompress(t.extractfile('.MTREE').read()).decode().splitlines()
    seen=set()
    for line in lines:
        if not line.startswith('./'): continue
        path,*fields=line.split()
        name=path[2:]
        assert name not in seen
        seen.add(name)
        attrs=dict(x.split('=',1) for x in fields)
        member=t.getmember(name)
        assert attrs['uid']==attrs['gid']=='0' and int(attrs['mode'],8)==member.mode
        if name in dirs:
            assert attrs['type']=='dir'
        else:
            assert attrs['type']=='file' and int(attrs['size'])==member.size and attrs['sha256digest']==expected[name]
    assert seen==dirs|expected.keys()
with output.open('xb') as f:
    f.write(blob)
print('PASS',len(expected)-1,'payload files, 187 notice records, exact hashes, ownership, modes, .MTREE')
print(len(blob),digest(output.read_bytes()),output.name)
