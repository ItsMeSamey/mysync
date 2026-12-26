# SPDX-License-Identifier: Apache-2.0
# Run only inside the reviewed read-only release namespace. See README.
if not __debug__:
    raise RuntimeError("Verification requires normal Python mode")
import runpy, json, hashlib
from pathlib import Path
for filename,d in [('scripts/package-native-linux.py','892c35fd42a6483acdc8db6e5461f650216bd7a2fbf4bef0e2a850636e02b715'),('scripts/package-linux.py','96d4b046cb2d8c96a207855c45767652072afebaab10a45f57f629e85fbd274e'),('/work/metadata.json','efef4f632a9ed21176dfd63b77cff760b9f1a7757f1a4c95c433f330992cb35e'),('Cargo.lock','bb6a65d25fcf837696b822539de32fb52f3a3f4da008069f1d0974ad8e3a1ed4')]:
    assert hashlib.sha256(Path(filename).read_bytes()).hexdigest()==d
m=runpy.run_path('scripts/package-native-linux.py')
c=m['load_collector']()
selected,d=m['selected_graph'](json.loads(Path('/work/metadata.json').read_bytes()),Path('/work/vendor'),c)
assert len(selected)==188 and d=='5727b60273b8a8923ca41a4112e1d593deca19ed78f32f4821b9b902ee7d4550'
for name,digest in [('/work/qualify-tree.py','51d52b435bad706be1ab1a5efe0100536b5a99035ccb6f7fc0b84451d43bdf14'),('/work/tree.stdout','8e949aa904b653722986c11422d1e1a84ded595cd2e3b8940df65e89805a0ca2')]:
    assert hashlib.sha256(Path(name).read_bytes()).hexdigest()==digest
tree=runpy.run_path('/work/qualify-tree.py')['normal_build_tree'](Path('/work/tree.stdout').read_text())
pkg={(p['name'],p['version']):p for p in selected}
assert len(pkg)==188 and set(pkg)-set(tree)=={('value-bag','1.14.1')}
selected=[p for p in selected if (p['name'],p['version']) in tree]
rows=[dict(id=p['id'],name=p['name'],version=p['version'],source=p['source'],features=sorted(tree[p['name'],p['version']])) for p in selected]
d=hashlib.sha256((json.dumps(sorted(rows,key=lambda row:row['id']),sort_keys=True,separators=(',',':'))+'\n').encode()).hexdigest()
assert len(selected)==187 and d=='f4f9dbf8a81df41608afcaa3086b260339e3993c78f471de7f7bc1ae526de343'
print('Graph verified',len(selected),d)
p=Path('/out/collected')
c.package_project_notices(p)
c.package_selected_dependency_notices(selected,p)
m['relocate_notices'](p,Path('/out/review/licenses'))
print('Notice index and file hashes verified')
