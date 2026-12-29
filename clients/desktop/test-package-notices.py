#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""No-Cargo regression for reversible, deterministic Rust notice staging."""
import gzip
import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

path=Path(__file__).with_name('package-notices.py')
spec=importlib.util.spec_from_file_location('client_notices',path)
notices=importlib.util.module_from_spec(spec)
spec.loader.exec_module(notices)

class RustNoticeTests(unittest.TestCase):
    def test_exact_bytes_deterministic_and_no_legacy_duplicate(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            rustdoc=root/'rustdoc'; (rustdoc/'licenses').mkdir(parents=True)
            text=b'<html><p>copyright and license text</p></html>'*4096
            (rustdoc/'COPYRIGHT-library.html').write_bytes(text)
            for name in ('MIT.txt','Apache-2.0.txt','LLVM-exception.txt'):
                (rustdoc/'licenses'/name).write_bytes(name.encode())
            destination=root/'stage'
            notices.stage_rust_standard_library_notices(rustdoc,destination)
            index=(destination/'NOTICE-INDEX.json').read_bytes()
            rows=json.loads(index)['files']; self.assertEqual(len(rows),4)
            gzip_bytes=(destination/'COPYRIGHT-library.html.gz').read_bytes()
            self.assertLess(len(gzip_bytes),len(text))
            for row in rows:
                stored=(destination/row['stored_path']).read_bytes()
                original=gzip.decompress(stored) if row['compression']=='gzip' else stored
                self.assertEqual(original,(rustdoc/row['original_path']).read_bytes())
                self.assertEqual(hashlib.sha256(original).hexdigest(),row['original_sha256'])
                self.assertEqual(hashlib.sha256(stored).hexdigest(),row['stored_sha256'])
                self.assertEqual((len(original),len(stored)),(row['original_bytes'],row['stored_bytes']))
            # A known identical old generated file needn't be stored twice.
            legacy=destination/'COPYRIGHT-library.html';legacy.write_bytes(text)
            notices.stage_rust_standard_library_notices(rustdoc,destination)
            self.assertFalse(legacy.exists())
            self.assertEqual((destination/'NOTICE-INDEX.json').read_bytes(),index)
            self.assertEqual((destination/'COPYRIGHT-library.html.gz').read_bytes(),gzip_bytes)
            # Unknown existing bytes are not removed as if they were identical.
            legacy.write_bytes(b'different existing attribution')
            notices.stage_rust_standard_library_notices(rustdoc,destination)
            self.assertEqual(legacy.read_bytes(),b'different existing attribution')

if __name__=='__main__': unittest.main()
