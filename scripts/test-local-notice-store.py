#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
import gzip
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from local_notice_store import local_notice_export

class LocalNoticeTests(unittest.TestCase):
    def test_shared_exact_store_and_own_stage_removal(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent) as tmp:
            root=Path(tmp); store=root/'durable'; common=b'Exact imported MIT notice'; distinct=b'Exact GPL notice'
            paths={}
            for package, texts in [('app',{'MIT':common,'vendor/GPL':distinct}),('client',{'MIT':common})]:
                stage=root/package; notices=stage/'usr/share/licenses'/package; notices.mkdir(parents=True)
                runtime=stage/'usr/bin/app';runtime.parent.mkdir(parents=True);runtime.write_bytes(b'Payload preserved')
                for rel,data in texts.items():
                    f=notices/rel;f.parent.mkdir(parents=True,exist_ok=True);f.write_bytes(data)
                record=local_notice_export(stage,notices,store,package)
                paths[package]=record; index=json.loads((store/record).read_text())
                self.assertEqual(index['package'],package);self.assertEqual(index['format'],'my-local-notices.v1')
                self.assertEqual(len(index['files']),len(texts));self.assertFalse(notices.exists());self.assertEqual(runtime.read_bytes(),b'Payload preserved')
                for row in index['files']:
                    original=texts[row['path'].split('/licenses/'+package+'/',1)[1]]
                    packed=(store/row['object']).read_bytes()
                    self.assertEqual(gzip.decompress(packed),original)
                    self.assertEqual(hashlib.sha256(original).hexdigest(),row['original_sha256'])
                    self.assertEqual(hashlib.sha256(packed).hexdigest(),row['stored_sha256'])
                    self.assertEqual((len(original),len(packed)),(row['original_bytes'],row['stored_bytes']))
            self.assertEqual(len(list((store/'objects/sha256').iterdir())),2)
            self.assertNotEqual(paths['app'],paths['client'])
            for record in paths.values():
                p=store/record;self.assertEqual(p.stem,hashlib.sha256(p.read_bytes()).hexdigest())

    def test_failure_never_removes_staged_notices(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent) as tmp:
            root=Path(tmp); stage=root/'stage'; notices=stage/'usr/share/licenses/a';notices.mkdir(parents=True)
            f=notices/'LICENSE';f.write_bytes(b'Actual third-party bytes')
            for invalid in (Path('relative'),stage/'inside',root/'disposable'/'inside'):
                with self.assertRaises(ValueError):local_notice_export(stage,notices,invalid,'a',disposable_roots=(root/'disposable',))
                self.assertTrue(f.is_file())
            linked=notices/'link'; linked.symlink_to(f)
            with self.assertRaises(ValueError):local_notice_export(stage,notices,root/'store','a')
            self.assertTrue(f.is_file());linked.unlink()
            obj=root/'store/objects/sha256'/f'{hashlib.sha256(f.read_bytes()).hexdigest()}.gz';obj.parent.mkdir(parents=True);obj.write_bytes(gzip.compress(b'Wrong text'))
            with self.assertRaises(ValueError):local_notice_export(stage,notices,root/'store','a')
            self.assertEqual(f.read_bytes(),b'Actual third-party bytes')

if __name__=='__main__':unittest.main()
