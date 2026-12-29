"""Host-only synthetic packaging contract tests; no builds or services."""
from __future__ import annotations

import importlib.util
import copy
import gzip
import json
from pathlib import Path
import stat
import tarfile
import tempfile
import unittest
from unittest.mock import patch

path = Path(__file__).with_name("package-native-linux.py")
spec = importlib.util.spec_from_file_location("native_packaging", path)
native = importlib.util.module_from_spec(spec)
spec.loader.exec_module(native)


class FakeCollector:
    @staticmethod
    def dependency_enabled(package, node, dependency, resolved):
        return dependency["enabled"]


class NativePackageTests(unittest.TestCase):
    def test_desktop_launcher(self):
        entry = (native.SOURCE / "native-desktop.desktop").read_text().splitlines()
        self.assertIn("Name=MySync", entry)
        self.assertIn("Exec=/usr/bin/mysync", entry)
        self.assertIn("mysync", native.BINARIES)
        self.assertEqual(native.PACKAGE, "smallthingz.centeral")

    def test_physical_and_relative_input_fence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "license").write_text("synthetic")
            self.assertEqual(native.relative_pin(root, "license"), root / "license")
            for name in ("../license", "/license", "./license", "sub//license", "sub\\license"):
                with self.subTest(name=name), self.assertRaises((ValueError, OSError)):
                    native.relative_pin(root, name)
            (root / "link").symlink_to(root / "license")
            with self.assertRaises(ValueError):
                native.relative_pin(root, "link")

    def test_archive_canonical_and_no_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            payload = root / "payload"
            (payload / "usr/bin").mkdir(parents=True)
            binary = payload / "usr/bin/mysync"
            binary.write_bytes(b"synthetic")
            binary.chmod(0o755)
            archive = root / "one.tar.gz"
            native.make_payload_archive(payload, archive)
            two = root / "two.tar.gz"
            native.make_payload_archive(payload, two)
            self.assertEqual(native.sha(archive), native.sha(two))
            with tarfile.open(archive) as stream:
                members = stream.getmembers()
                self.assertEqual([m.name for m in members],
                                 ["payload", "payload/usr", "payload/usr/bin", "payload/usr/bin/mysync"])
                self.assertTrue(all((m.uid, m.gid, m.mtime) == (0, 0, 0) for m in members))
                self.assertEqual(stat.S_IMODE(members[-1].mode), 0o755)
                self.assertEqual(stream.extractfile(members[-1]).read(), b"synthetic")
            (payload / "bad").symlink_to(binary)
            with self.assertRaises(ValueError):
                native.make_payload_archive(payload, root / "bad.tar.gz")

    def test_resume_service_payload_exact_members_and_pins(self):
        collector = native.load_collector()
        expected = {
            "usr/lib/systemd/user/centeral-provider.service":
                ("packaging/centeral-provider.service", "unit_sha256", 0o644),
            "usr/lib/systemd/user/centeral-wake.service":
                ("packaging/linux/centeral-wake.service", "wake_unit_sha256", 0o644),
            "usr/lib/centeral/wake":
                ("packaging/linux/centeral-wake", "wake_script_sha256", 0o755),
        }
        receipt = {pin: native.sha(native.ROOT / source)
                   for source, pin, mode in expected.values()}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            payload = root / "payload"
            native.stage_service_payload(collector, payload, receipt)
            files = {p.relative_to(payload).as_posix() for p in payload.rglob("*")
                     if p.is_file()}
            self.assertEqual(files, set(expected))
            for destination, (source, pin, mode) in expected.items():
                path = payload / destination
                self.assertEqual(native.sha(path), receipt[pin])
                self.assertEqual(stat.S_IMODE(path.lstat().st_mode), mode)
                self.assertEqual(path.read_bytes(), (native.ROOT / source).read_bytes())
            self.assertIn("ExecStart=/usr/lib/centeral/wake",
                          (payload / "usr/lib/systemd/user/centeral-wake.service").read_text())
            for index, altered in enumerate(receipt):
                with self.subTest(pin=altered), self.assertRaisesRegex(ValueError, "digest changed"):
                    native.stage_service_payload(collector, root / f"bad{index}",
                                                 {**receipt, altered: "0" * 64})
            self.assertEqual(native.FORMAT, "centeral.native-desktop-prebuilt.v2")

    def test_dependency_notice_relocation_preserves_index_prefix(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            notices = root / "notices"
            rel = "share/dependency-notices/fixture/00-LICENSE"
            source = notices / rel
            source.parent.mkdir(parents=True)
            source.write_text("synthetic dependency notice")
            digest = native.sha(source)
            index = [{"name":"fixture","files":[{"path":rel,"sha256":digest}]}]
            (notices / "share/dependency-notices.json").write_text(json.dumps(index))
            licenses = root / "payload/usr/share/licenses/centeral"
            native.relocate_notices(notices, licenses)
            self.assertFalse(notices.exists())
            restored = json.loads((licenses / "share/dependency-notices.json").read_text())
            self.assertEqual(restored, index)
            self.assertEqual(native.sha(licenses / restored[0]["files"][0]["path"]), digest)

    def test_shared_ui_receipt_and_exact_source_pin(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            ui = root / "shared"
            ui.mkdir()
            pin = root / "shared-ui.pin"
            commit, tree = "1" * 40, "2" * 40
            rows = ["commit=" + commit, "tree=" + tree, "archive_sha256=" + "3" * 64,
                    "component=qt/applications/central", "license_root=LICENSE.txt",
                    "license_derived=qt/include/smallthingz/LICENSE-myted",
                    "license_theme=qt/licenses/MyVid-MIT.txt"]
            for relative in sorted(native.UI_SELECTED_PATHS):
                f = ui / relative
                f.parent.mkdir(parents=True, exist_ok=True)
                f.write_text("synthetic " + relative)
                rows.append("file." + relative + "=" + native.sha(f))
            pin.write_text("\n".join(rows) + "\n")
            receipt = {"commit": commit, "tree": tree}
            native.verify_ui_selection(pin, ui, receipt)
            for wrong in ({"commit": "4" * 40, "tree": tree},
                          {"commit": commit, "tree": "4" * 40}):
                with self.assertRaisesRegex(ValueError, "pinned shared UI commit/tree"):
                    native.verify_ui_selection(pin, ui, wrong)
            (ui / "qt/applications/central/include/smallthingz/central/panel.hpp").write_text("changed")
            with self.assertRaisesRegex(ValueError, "digest changed"):
                native.verify_ui_selection(pin, ui, receipt)

    def test_generated_recipe_leaves_ownership_to_fakeroot(self):
        import shlex
        template = (native.SOURCE / "native-desktop.PKGBUILD.in").read_text()
        self.assertEqual(template.count("@PAYLOAD_SHA256@"), 1)
        self.assertEqual(template.count("@PKGREL@"), 1)
        recipe = template.replace("@PAYLOAD_SHA256@", "a" * 64).replace("@PKGREL@", "1")
        body = recipe.split("package() {\n", 1)[1].split("\n}", 1)[0]
        commands = [shlex.split(line) for line in body.splitlines()
                    if line.strip() and not line.lstrip().startswith("#")]
        self.assertEqual(commands, [["cp", "-a", "--no-preserve=ownership",
                                     "$srcdir/payload/usr", "$pkgdir/"]])
        self.assertIn("sha256sums=('" + "a" * 64 + "')", recipe)
        self.assertIn("pkgrel=1", recipe)
        dependencies = recipe.split("depends=(", 1)[1].split(")", 1)[0]
        self.assertEqual(shlex.split(dependencies), native.RUNTIME_DEPS)

    def test_folder_helper_owned_by_desktop_and_provider_remains_runtime(self):
        expected = {"centeral-folders", "mysync", "centeral-account", "centeral-passwords"}
        self.assertEqual(set(native.BINARIES), expected)
        qualified = {name: {"sha256": "a" * 64, "bytes": 128} for name in expected}
        native.exact_keys(qualified, set(native.BINARIES), "binary set")
        with self.assertRaises(ValueError):
            native.exact_keys({**qualified, "centeral-provider": {}}, set(native.BINARIES), "binary set")
        with self.assertRaises(ValueError):
            native.exact_keys({name: row for name, row in qualified.items() if name != "centeral-folders"},
                              set(native.BINARIES), "binary set")
        template = (native.SOURCE / "native-desktop.PKGBUILD.in").read_text()
        self.assertIn("'smallthingz.central-runtime>=0.1.0-2'", template)
        self.assertIn("smallthingz.central-runtime>=0.1.0-2", native.RUNTIME_DEPS)
        for field in ("conflicts", "replaces"):
            value = template.split(field + "=(", 1)[1].split(")", 1)[0]
            self.assertNotIn("smallthingz.central-runtime", value)

    def test_retained_binary_provenance_and_exact_mtree(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "desc").write_text("%NAME%\nsmallthingz.centeral\n\n%VERSION%\n0.1.0-3\n")
            entries = ["./usr/bin/" + n + " size=128 sha256digest=" + "a" * 64
                       for n in native.BINARIES if n != "centeral-folders"]
            (root / "mtree").write_bytes(gzip.compress(("\n".join(entries) + "\n").encode()))
            pin = {"name": native.PACKAGE, "version": "0.1.0-3",
                   "desc_sha256": native.sha(root / "desc"), "mtree_sha256": native.sha(root / "mtree")}
            receipt = {"format": native.RETAINED_FORMAT, "source_commit": "1" * 40,
                       "source_tree": "2" * 40, "retained_package": pin,
                       "binaries": {}}
            for name in native.BINARIES:
                provenance = ({"kind": "compiled", "source_commit": "1" * 40, "source_tree": "2" * 40}
                              if name == "centeral-folders" else
                              {"kind": "retained_installed", "source_commit": None,
                               "package": native.PACKAGE, "version": "0.1.0-3"})
                receipt["binaries"][name] = {"sha256": "a" * 64, "bytes": 128, "provenance": provenance}
            native.binary_identities(receipt, root)
            with self.assertRaises(ValueError):
                native.binary_identities(receipt, None)
            for name, key, value in (("mysync", "sha256", "b" * 64),
                                     ("centeral-account", "bytes", 129)):
                altered = copy.deepcopy(receipt); altered["binaries"][name][key] = value
                with self.assertRaisesRegex(ValueError, "MTREE"):
                    native.binary_identities(altered, root)
            altered = copy.deepcopy(receipt)
            altered["binaries"]["mysync"]["provenance"]["source_commit"] = "1" * 40
            with self.assertRaisesRegex(ValueError, "not be attributed"):
                native.binary_identities(altered, root)
            altered = copy.deepcopy(receipt)
            altered["binaries"]["centeral-folders"]["provenance"]["source_tree"] = "3" * 40
            with self.assertRaisesRegex(ValueError, "source mismatch"):
                native.binary_identities(altered, root)
            (root / "desc").write_text("changed")
            with self.assertRaisesRegex(ValueError, "digest changed"):
                native.binary_identities(receipt, root)

    def test_selected_graph_exact_features_and_ignores_inactive_legacy(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve() / "src"
            vendor = root.parent / "vendor"
            root.mkdir()
            vendor.mkdir()
            for location in (root, vendor):
                (location / "Cargo.toml").write_text("synthetic")
            p = {"id":"p", "name":"centeral", "version":"0.1.0", "source":None,
                 "manifest_path":str(root / "Cargo.toml")}
            dep = {"id":"d", "name":"iced", "version":"0.1.0",
                   "source":"registry+https://github.com/rust-lang/crates.io-index",
                   "manifest_path":str(vendor / "Cargo.toml")}
            edge = {"pkg":"d","enabled":False}
            node = {"id":"p", "features":sorted(native.FEATURES), "deps":[edge]}
            metadata = {"workspace_root":str(root), "packages":[p, dep],
                        "resolve":{"root":"p", "nodes":[node, {"id":"d","features":[],"deps":[]}]}}
            with patch.object(native,"ROOT",root):
                selected, fingerprint = native.selected_graph(metadata,vendor,FakeCollector)
                self.assertEqual(selected,[p])
                self.assertIsNotNone(native.HEX.fullmatch(fingerprint))
                edge["enabled"] = True
                with self.assertRaisesRegex(ValueError,"Legacy frontend"):
                    native.selected_graph(metadata,vendor,FakeCollector)
                dep["name"] = "peeroxide"
                metadata["resolve"]["nodes"][1]["features"] = ["owned-relay-fixture"]
                with self.assertRaisesRegex(ValueError,"Dev-only owned relay fixture"):
                    native.selected_graph(metadata,vendor,FakeCollector)
                edge["enabled"] = False
                node["features"].append("desktop")
                with self.assertRaisesRegex(ValueError,"Wrong native desktop"):
                    native.selected_graph(metadata,vendor,FakeCollector)


class ProductionGraphTests(unittest.TestCase):
    def fixture(self, path):
        root = path / "src"; vendor = path / "vendor"; root.mkdir(); vendor.mkdir()
        (root / "Cargo.toml").write_text("synthetic")
        leaf = vendor / "peeroxide-1.0.0"; leaf.mkdir(); (leaf / "Cargo.toml").write_text("synthetic")
        p = {"id":"p", "name":"centeral", "version":"0.1.0", "source":None,
             "manifest_path":str(root / "Cargo.toml"), "features":{x:[] for x in (*native.FEATURES,"typed-keyboard-broker")}}
        dep = {"id":"d", "name":"peeroxide", "version":"1.0.0",
               "source":"registry+https://github.com/rust-lang/crates.io-index",
               "manifest_path":str(leaf / "Cargo.toml"), "features":{"normal":[],"owned-relay-fixture":[]}}
        metadata = {"workspace_root":str(root), "packages":[p,dep], "resolve":{"root":"p","nodes":[
            {"id":"p","features":[*native.FEATURES,"typed-keyboard-broker"],"deps":[]},
            {"id":"d","features":["normal","owned-relay-fixture"],"deps":[]}]}}
        features = sorted(native.FEATURES)
        tree = f"centeral v0.1.0 ({root})|{','.join(features)}\npeeroxide v1.0.0|normal\n"
        profile = {"opt_level":"3","debug_assertions":False,"test":False}
        artifacts = [{"reason":"compiler-artifact","package_id":"d","manifest_path":dep["manifest_path"],
                      "features":["normal"],"profile":profile,"target":{"kind":["lib"],"name":"peeroxide"}}]
        pins = {}
        build = path / native.TARGET / "release"; build.mkdir(parents=True)
        for name in ("centeral-provider","centeral-folders"):
            exe = build/name; exe.write_bytes(b"synthetic release identity"*10)
            pins[name] = {"sha256":native.sha(exe),"bytes":exe.stat().st_size}
            artifacts.append({"reason":"compiler-artifact","package_id":"p","manifest_path":p["manifest_path"],
                              "features":features,"profile":profile,"target":{"kind":["bin"],"name":name},
                              "executable":str(exe),"filenames":[str(exe)]})
        artifacts.append({"reason":"build-finished","success":True})
        receipt = {"release_provider":pins["centeral-provider"],"binaries":{"centeral-folders":pins["centeral-folders"]}}
        return root,vendor,metadata,tree,artifacts,receipt

    @staticmethod
    def stream(artifacts):
        return "".join(json.dumps(row)+"\n" for row in artifacts)

    def test_workspace_union_is_not_actual_production(self):
        with tempfile.TemporaryDirectory() as tmp:
            root,vendor,metadata,tree,artifacts,receipt = self.fixture(Path(tmp))
            with patch.object(native,"ROOT",root):
                with self.assertRaisesRegex(ValueError,"Wrong native desktop"):
                    native.selected_graph(metadata,vendor,FakeCollector)
                selected, digest, bins = native.production_graph(metadata,vendor,tree,self.stream(artifacts))
                self.assertEqual({p["id"] for p in selected},{"p","d"})
                self.assertIsNotNone(native.HEX.fullmatch(digest))
                native.verify_release_binaries(bins,receipt)
                # Actual host/build feature variants must not be collapsed.
                variants = copy.deepcopy(artifacts); extra = copy.deepcopy(variants[0]); extra["features"] = []
                variants.insert(0,extra)
                _, other, _ = native.production_graph(metadata,vendor,tree+"peeroxide v1.0.0|\n",self.stream(variants))
                self.assertNotEqual(digest,other)

    def test_rejects_extra_missing_ambiguous_or_malformed_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            root,vendor,metadata,tree,artifacts,_ = self.fixture(Path(tmp)); stream=self.stream(artifacts)
            with patch.object(native,"ROOT",root):
                for invalid in (tree.splitlines()[0]+"\n",tree+"peeroxide v1.0.0|\n",tree+"unknown v1.0.0|\n",
                                tree+"bogus",tree.replace("|normal\n","|normal,normal\n"),
                                tree.replace("|normal\n","|owned-relay-fixture\n"),
                                tree.replace("local-account,mesh-core","local-account,mesh-core,typed-keyboard-broker")):
                    with self.subTest(invalid=invalid),self.assertRaises(ValueError):
                        native.production_graph(metadata,vendor,invalid,stream)
                ambiguous=copy.deepcopy(metadata); duplicate=copy.deepcopy(ambiguous["packages"][1]); duplicate["id"]="d2"
                ambiguous["packages"].append(duplicate); ambiguous["resolve"]["nodes"].append({"id":"d2"})
                with self.assertRaisesRegex(ValueError,"ambiguous"):
                    native.production_graph(ambiguous,vendor,tree,stream)

    def test_rejects_actual_artifact_mismatch_and_unsuccessful_terminal(self):
        with tempfile.TemporaryDirectory() as tmp:
            root,vendor,metadata,tree,artifacts,_=self.fixture(Path(tmp))
            with patch.object(native,"ROOT",root):
                cases=[]
                changed=copy.deepcopy(artifacts); changed[0]["features"]=[]; cases.append(changed)
                changed=copy.deepcopy(artifacts); changed[0]["features"]=["owned-relay-fixture"];cases.append(changed)
                changed=copy.deepcopy(artifacts); changed[0]["manifest_path"]=str(root/"Cargo.toml");cases.append(changed)
                changed=copy.deepcopy(artifacts); changed[1]["profile"]["test"]=True;cases.append(changed)
                changed=copy.deepcopy(artifacts);changed[-1]["success"]=False;cases.append(changed)
                cases.extend([artifacts[1:],artifacts[:-1],artifacts+[artifacts[0]]])
                for changed in cases:
                    with self.assertRaises(ValueError):native.production_graph(metadata,vendor,tree,self.stream(changed))

    def test_release_executable_receipt_and_runtime_requirement(self):
        with tempfile.TemporaryDirectory() as tmp:
            root,vendor,metadata,tree,artifacts,receipt=self.fixture(Path(tmp))
            with patch.object(native,"ROOT",root):
                _,_,bins=native.production_graph(metadata,vendor,tree,self.stream(artifacts))
                native.verify_release_binaries(bins,receipt)
                with self.assertRaises(ValueError):native.verify_release_binaries({"centeral-folders":bins["centeral-folders"]},receipt)
                wrong=copy.deepcopy(bins); wrong["centeral-provider"]["profile"]["opt_level"]="0"
                with self.assertRaisesRegex(ValueError,"optimized release"):native.verify_release_binaries(wrong,receipt)
                wrong=copy.deepcopy(receipt); wrong["release_provider"]["sha256"]="0"*64
                with self.assertRaises(ValueError):native.verify_release_binaries(bins,wrong)
                self.assertEqual(native.RUNTIME_DEPS[-1],"smallthingz.central-runtime>=0.1.0-2")
                self.assertEqual(native.PRODUCTION_RUNTIME_DEPS[-1],"smallthingz.central-runtime>=0.1.0-5")
                self.assertEqual(native.RUNTIME_DEPS[:-1],native.PRODUCTION_RUNTIME_DEPS[:-1])

    def test_account_ui_actual_single_rust_binary_and_retained_scope(self):
        with tempfile.TemporaryDirectory() as tmp:
            root,vendor,metadata,tree,artifacts,_=self.fixture(Path(tmp))
            account=copy.deepcopy(artifacts[1]);account["target"]["name"]="centeral-account"
            exe=Path(account["executable"]).with_name("centeral-account")
            exe.write_bytes(b"new account product"*10)
            account["executable"]=str(exe);account["filenames"]=[str(exe)]
            pins={"format":native.ACCOUNT_UI_FORMAT,"binaries":{"centeral-account":{"sha256":native.sha(exe),"bytes":exe.stat().st_size}}}
            current=[artifacts[0],account,artifacts[-1]]
            with patch.object(native,"ROOT",root):
                _,_,bins=native.production_graph(metadata,vendor,tree,self.stream(current),frozenset({"centeral-account"}))
                native.verify_release_binaries(bins,pins)
                for invalid in (current[:1]+current[-1:], current[:2]+[artifacts[1],current[-1]]):
                    with self.assertRaises(ValueError):
                        native.production_graph(metadata,vendor,tree,self.stream(invalid),frozenset({"centeral-account"}))
                wrong=copy.deepcopy(pins);wrong["binaries"]["centeral-account"]["sha256"]="0"*64
                with self.assertRaises(ValueError):native.verify_release_binaries(bins,wrong)

    def test_v6_exact_two_client_release_graph_no_provider(self):
        with tempfile.TemporaryDirectory() as tmp:
            root,vendor,metadata,tree,artifacts,_=self.fixture(Path(tmp))
            clients=[];pins={"format":native.CLIENT_HELPERS_FORMAT,"binaries":{}}
            for name in ("centeral-account","centeral-control-sync"):
                binary=copy.deepcopy(artifacts[1]);binary["target"]["name"]=name
                exe=Path(binary["executable"]).with_name(name);exe.write_bytes(name.encode()*12)
                binary["executable"]=str(exe);binary["filenames"]=[str(exe)]
                pins["binaries"][name]={"sha256":native.sha(exe),"bytes":exe.stat().st_size}
                clients.append(binary)
            current=[artifacts[0],*clients,artifacts[-1]]
            expected=native.product_release_binaries(pins)
            self.assertEqual(expected,frozenset({"centeral-account","centeral-control-sync"}))
            with patch.object(native,"ROOT",root):
                _,_,bins=native.production_graph(metadata,vendor,tree,self.stream(current),expected)
                native.verify_release_binaries(bins,pins)
                for invalid in (current[:2]+current[-1:],current[:-1]+[artifacts[1],current[-1]]):
                    with self.assertRaises(ValueError):native.production_graph(metadata,vendor,tree,self.stream(invalid),expected)
                wrong=copy.deepcopy(pins);wrong["binaries"]["centeral-control-sync"]["sha256"]="0"*64
                with self.assertRaises(ValueError):native.verify_release_binaries(bins,wrong)


class AccountUiRetainedTests(unittest.TestCase):
    def fixture(self,root,pkgrel=6,payload_format="centeral.native-desktop-payload.v4"):
        prefix=f"usr/share/licenses/{native.PACKAGE}/"
        version=f"0.1.0-{pkgrel}"
        (root/"desc").write_text(f"%NAME%\nsmallthingz.centeral\n\n%VERSION%\n{version}\n")
        notice=root/"dependency-notices.json"
        rows=[{"name":"fixture","version":"1.0.0","source":None,"license_expression":"MIT",
               "files":[{"path":"share/dependency-notices/old-id/00-LICENSE","sha256":"c"*64}]}]
        notice.write_text(json.dumps(rows))
        project={name:{"sha256":"d"*64,"bytes":300,"mode":420} for name in ("LICENSE","NOTICE","THIRD_PARTY_LICENSES.md")}
        files={prefix+"share/"+name:pin for name,pin in project.items()}
        files[prefix+"share/dependency-notices.json"]={"sha256":native.sha(notice),"bytes":notice.stat().st_size,"mode":420}
        files[prefix+rows[0]["files"][0]["path"]]={"sha256":"c"*64,"bytes":200,"mode":420}
        manifest=root/"payload-manifest.json"
        old={"format":payload_format,"package":native.PACKAGE,"target":native.TARGET,
             "pkgrel":pkgrel,"cargo_lock_sha256":"e"*64,"files":files}
        manifest.write_text(json.dumps(old))
        old_rows={**files,prefix+"payload-manifest.json":{"sha256":native.sha(manifest),"bytes":manifest.stat().st_size}}
        for name in native.BINARIES:old_rows["usr/bin/"+name]={"sha256":"a"*64,"bytes":128}
        (root/"mtree").write_bytes(gzip.compress("".join(f"./{p} size={v['bytes']} sha256digest={v['sha256']}\n" for p,v in old_rows.items()).encode()))
        retained={"name":native.PACKAGE,"version":version,"desc_sha256":native.sha(root/"desc"),
                  "mtree_sha256":native.sha(root/"mtree"),"manifest_sha256":native.sha(manifest)}
        receipt={"format":native.ACCOUNT_UI_FORMAT,"source_commit":"1"*40,"source_tree":"2"*40,
                 "cargo_lock_sha256":"e"*64,"retained_package":retained,"binaries":{}}
        for name in native.BINARIES:
            compiled=name in {"centeral-account","mysync"}
            receipt["binaries"][name]={"sha256":("b" if compiled else "a")*64,"bytes":256 if compiled else 128,
                "provenance":{"kind":"compiled","source_commit":"1"*40,"source_tree":"2"*40} if compiled else
                    {"kind":"retained_installed","source_commit":None,"package":native.PACKAGE,"version":version}}
        return receipt,rows

    def test_exact_v5_compiled_and_retained_provenance(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve();receipt,_=self.fixture(root)
            native.binary_identities(receipt,root)
            for name in ("centeral-folders","centeral-passwords"):
                wrong=copy.deepcopy(receipt);wrong["binaries"][name]["sha256"]="f"*64
                with self.assertRaisesRegex(ValueError,"MTREE"):native.binary_identities(wrong,root)
            for name in ("centeral-account","mysync"):
                wrong=copy.deepcopy(receipt);wrong["binaries"][name]["provenance"]["source_tree"]="3"*40
                with self.assertRaisesRegex(ValueError,"source mismatch"):native.binary_identities(wrong,root)
            wrong=copy.deepcopy(receipt);wrong["binaries"]["centeral-folders"]["provenance"]=wrong["binaries"]["centeral-account"]["provenance"]
            with self.assertRaises(ValueError):native.binary_identities(wrong,root)

    def test_v6_new_clients_and_retained_desktop7_exact_provenance(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve();receipt,_=self.fixture(root,7,"centeral.native-desktop-payload.v5")
            receipt["format"]=native.CLIENT_HELPERS_FORMAT
            receipt["binaries"]["mysync"]={"sha256":"a"*64,"bytes":128,
                "provenance":{"kind":"retained_installed","source_commit":None,"package":native.PACKAGE,
                              "version":receipt["retained_package"]["version"]}}
            receipt["binaries"]["centeral-control-sync"]={"sha256":"b"*64,"bytes":256,
                "provenance":{"kind":"compiled","source_commit":"1"*40,"source_tree":"2"*40}}
            native.binary_identities(receipt,root)
            self.assertEqual(set(native.package_binaries(receipt)),set(native.BINARIES)|{"centeral-control-sync"})
            self.assertEqual(native.compiled_package_binaries(receipt),{"centeral-account","centeral-control-sync"})
            native.retained_notice_proof(root,receipt)
            for name in ("mysync","centeral-folders","centeral-passwords"):
                wrong=copy.deepcopy(receipt);wrong["binaries"][name]["sha256"]="f"*64
                with self.assertRaisesRegex(ValueError,"MTREE"):native.binary_identities(wrong,root)
            wrong=copy.deepcopy(receipt);wrong["binaries"].pop("centeral-control-sync")
            with self.assertRaises(ValueError):native.binary_identities(wrong,root)
            wrong=copy.deepcopy(receipt);wrong["binaries"]["centeral-control-sync"]["provenance"]=wrong["binaries"]["mysync"]["provenance"]
            with self.assertRaises(ValueError):native.binary_identities(wrong,root)
            wrong=copy.deepcopy(receipt);wrong["binaries"]["mysync"]["provenance"]=wrong["binaries"]["centeral-account"]["provenance"]
            with self.assertRaises(ValueError):native.binary_identities(wrong,root)

    def test_retained_notice_index_exact_mtree_and_lock(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve();receipt,rows=self.fixture(root)
            old,project=native.retained_notice_proof(root,receipt)
            self.assertEqual(native.canonical_notice_rows(old),native.canonical_notice_rows(rows))
            renamed=copy.deepcopy(rows);renamed[0]["files"][0]["path"]="share/dependency-notices/new-id/01-LICENSE"
            self.assertEqual(native.canonical_notice_rows(old),native.canonical_notice_rows(renamed))
            changed=copy.deepcopy(renamed);changed[0]["files"][0]["sha256"]="f"*64
            self.assertNotEqual(native.canonical_notice_rows(old),native.canonical_notice_rows(changed))
            self.assertEqual(set(project),{"LICENSE","NOTICE","THIRD_PARTY_LICENSES.md"})
            wrong=copy.deepcopy(receipt);wrong["cargo_lock_sha256"]="f"*64
            with self.assertRaisesRegex(ValueError,"lock differs"):native.retained_notice_proof(root,wrong)
            notice=root/"dependency-notices.json";notice.write_text("[]")
            with self.assertRaisesRegex(ValueError,"index differs"):native.retained_notice_proof(root,receipt)
            # Even a recomputed manifest digest cannot replace the historical installed MTREE.
            self.fixture(root);oldfile=root/"payload-manifest.json"
            data=json.loads(oldfile.read_text());data["pkgrel"]=7;oldfile.write_text(json.dumps(data))
            wrong=copy.deepcopy(receipt);wrong["retained_package"]["manifest_sha256"]=native.sha(oldfile)
            with self.assertRaises(ValueError):native.retained_notice_proof(root,wrong)


if __name__ == "__main__":
    unittest.main()
