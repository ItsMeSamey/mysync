#!/usr/bin/env python3
"""Private synthetic client package ownership, ABI and legal record tests."""
import importlib.util
from pathlib import Path
import json
import tempfile
import tarfile
import unittest
from unittest.mock import patch
from types import SimpleNamespace
here=Path(__file__).resolve()
spec=importlib.util.spec_from_file_location("package_native_client",here.with_name("package-native-client.py"))
client=importlib.util.module_from_spec(spec);spec.loader.exec_module(client)
spec=importlib.util.spec_from_file_location("local_notice_store",here.with_name("local_notice_store.py"))
notices=importlib.util.module_from_spec(spec);spec.loader.exec_module(notices)

class ClientPackageTests(unittest.TestCase):
    def stage(self,root):
        stage=root/"stage";stage.mkdir()
        for rel in sorted(client.REQUIRED):
            p=stage/rel;p.parent.mkdir(parents=True,exist_ok=True);p.write_bytes(rel.encode());p.chmod(0o644)
        for rel,target in client.LINKS.items():(stage/rel).symlink_to(target)
        notice=(stage/client.NOTICE/"share/dependency-notices/fixture/00-LICENSE")
        notice.parent.mkdir(parents=True);notice.write_bytes(b"synthetic required notice")
        index=[{"name":"fixture","license_expression":"MIT","files":[{"path":notice.relative_to(stage/client.NOTICE).as_posix(),"sha256":client.policy.sha(notice)}]}]
        (stage/client.INDEX).write_text(json.dumps(index))
        exports=sorted(client.policy.CLIENT_ABI_EXPORTS|client.policy.MODE_POLICY["control-portable"]["exports"])
        proof={"client_sha256":client.policy.sha(stage/client.DSO),"client_header_sha256":client.policy.sha(stage/client.HEADER),
               "client_soname":"libmysync.so.1","client_exports":exports,"modes":{"control-portable":{}}}
        dynamic="Library soname: [libmysync.so.1]\nShared library: [libc.so.6]"
        symbols="\n".join(" 1: 0 1 FUNC GLOBAL DEFAULT 12 mysync_v1_"+e+"@@MYSYNC_1" for e in exports)
        return stage,proof,dynamic,symbols,notice
    def validate(self,stage,proof,dynamic,symbols,external=None):
        with patch.object(client.subprocess,"run",side_effect=[SimpleNamespace(stdout=dynamic),SimpleNamespace(stdout=symbols),SimpleNamespace(stdout=dynamic)]):
            return client.validate_stage(stage,proof,external)
    def test_default_exact_payload_and_links(self):
        with tempfile.TemporaryDirectory(dir=here.parents[1]) as tmp:
            root=Path(tmp);stage,proof,dynamic,symbols,notice=self.stage(root)
            self.validate(stage,proof,dynamic,symbols)
            path=root/"archive.tar.gz"
            client.policy.make_payload_archive(stage,path,skip_paths=frozenset(client.LINKS),canonical_modes=True)
            with tarfile.open(path) as a:
                self.assertFalse(any(x.issym() for x in a.getmembers()))
                self.assertEqual(a.extractfile("payload/"+client.HEADER).read(),(stage/client.HEADER).read_bytes())
                self.assertEqual(a.getmember("payload/"+client.DSO).mode,0o644)
            extra=stage/"usr/bin/helper";extra.parent.mkdir();extra.write_bytes(b"not allowed")
            with self.assertRaises(ValueError):self.validate(stage,proof,dynamic,symbols)
            extra.unlink();extra.parent.rmdir()
            notice.write_bytes(b"changed")
            with self.assertRaises(ValueError):self.validate(stage,proof,dynamic,symbols)
    def test_external_exact_store_and_retired_stage(self):
        with tempfile.TemporaryDirectory(dir=here.parents[1]) as tmp:
            root=Path(tmp);stage,proof,dynamic,symbols,notice=self.stage(root)
            store=root/"durable-notices"
            record=notices.local_notice_export(stage,stage/client.NOTICE,store,"libmysync")
            ref=stage/client.REFERENCE;ref.parent.mkdir(parents=True,exist_ok=True)
            ref.write_text(json.dumps({"format":"my-local-notice-reference.v1","record":record}))
            self.assertFalse(notice.exists())
            self.validate(stage,proof,dynamic,symbols,store)
            with self.assertRaises(ValueError):self.validate(stage,proof,dynamic,symbols)
            manifest=json.loads((store/record).read_text());obj=store/manifest["files"][0]["object"]
            obj.write_bytes(b"changed")
            with self.assertRaises(ValueError):self.validate(stage,proof,dynamic,symbols,store)
if __name__=="__main__":unittest.main()
