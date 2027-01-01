"""Host-only synthetic packaging contract tests; no builds or services."""
from __future__ import annotations

import importlib.util
import copy
import gzip
import json
import os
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
        self.assertEqual(native.PACKAGE, "itsmesamey.mysync")

    def test_unified_package_has_one_executable_and_atomic_dependency(self):
        recipe = (native.SOURCE / "native-unified.PKGBUILD.in").read_text()
        self.assertIn("pkgname=itsmesamey.mysync", recipe)
        self.assertNotIn("pkgname=(", recipe)
        self.assertIn('cp -a --no-preserve=ownership "$srcdir/payload/usr/."', recipe)
        self.assertIn("provides=('smallthingz.centeral' @PROVIDER_CAPABILITIES@)", recipe)
        self.assertIn("conflicts=('smallthingz.centeral' 'smallthingz.central-runtime' 'smallthingz.central-status')", recipe)
        self.assertIn("replaces=('smallthingz.centeral' 'smallthingz.central-runtime' 'smallthingz.central-status')", recipe)
        self.assertNotIn("smallthingz.central-runtime=$pkgver-$pkgrel", recipe)

    def test_unified_license_metadata_uses_selected_declarations(self):
        selected = [{"name":"one","license":"MIT OR Apache-2.0"},
                    {"name":"two","license":"GPL-3.0-only"},
                    {"name":"three","license":None}]
        result = native.runtime_recipe_licenses(selected)
        self.assertIn("'MIT'", result)
        self.assertIn("'GPL-3.0-only'", result)
        self.assertIn("'MIT OR Apache-2.0'", result)
        self.assertIn("'LicenseRef-Notice-three'", result)
        self.assertNotIn("GPL", native.runtime_recipe_licenses(selected[:1]))
        with self.assertRaises(ValueError):
            native.runtime_recipe_licenses([{"name":"bad","license":"MIT'; echo bad"}])

    def test_unified_provider_api_proof_is_exact_and_complete(self):
        receipt = {"source_commit": "1"*40, "source_tree": "2"*40,
                   "binaries": {"mysync": {"sha256": "3"*64}}}
        proof = {"format": "mysync.native-provider-api-proof.v1",
                 "source_commit": receipt["source_commit"],
                 "source_tree": receipt["source_tree"],
                 "dispatcher_sha256": "3"*64,
                 "client_sha256": "4"*64,
                 "client_soname": "libmysync.so.1",
                 "capability": "mysync-ore1-resource=1",
                 "checks": dict.fromkeys(("actual_kernel_peer_identity",
                   "actual_ordinary_resource", "actual_roster",
                   "cancel_without_replay", "provider_generation_refusal"), True)}
        native.verify_provider_api_proof(proof, receipt)
        for field, value in (
                ("dispatcher_sha256", "5"*64), ("source_commit", "5"*40),
                ("source_tree", "6"*40), ("client_sha256", "invalid"),
                ("client_soname", "libmysync.so.2"),
                ("capability", "mysync-ore1-resource=2")):
            with self.subTest(field=field), self.assertRaises(ValueError):
                native.verify_provider_api_proof({**proof, field:value}, receipt)
        for check in proof["checks"]:
            with self.subTest(check=check), self.assertRaises(ValueError):
                native.verify_provider_api_proof(
                    {**proof, "checks": {**proof["checks"], check: False}}, receipt)
            with self.subTest(missing=check), self.assertRaises(ValueError):
                native.verify_provider_api_proof(
                    {**proof, "checks": {k: v for k,v in proof["checks"].items() if k != check}}, receipt)

    def test_vault_link_dependency_needs_both_symbols_and_actual_same_generation_checks(self):
        symbols = ["vault_identity", "vault_exchange"]
        checks = dict.fromkeys(native.VAULT_RUNTIME_CHECKS, True)
        for exports in ([], symbols[:1], symbols[1:], symbols):
            for evidence in ({}, checks, {**checks, "actual_vault_fields1_bidirectional":False}):
                caps = native.client_capabilities({"format":"mysync.native-provider-api-proof.v2",
                    "client_exports": exports, "vault_checks":evidence})
                self.assertEqual("mysync-client-vault=1" in caps, exports == symbols and evidence==checks)
        self.assertNotIn("mysync-client-vault=1",native.client_capabilities({"client_exports":symbols}))

    def test_specialized_capability_requires_exact_feature_export_and_real_checks(self):
        receipt = {"source_commit": "1"*40, "source_tree": "2"*40,
                   "binaries": {"mysync":{"sha256":"3"*64}},
                   "selected_features":sorted(native.UNIFIED_FEATURES|native.SPECIALIZED_SOURCE_FEATURES)}
        modes={m:dict.fromkeys(policy["checks"],True) for m,policy in native.MODE_POLICY.items()}
        exports=set(native.CLIENT_ABI_EXPORTS)
        for policy in native.MODE_POLICY.values(): exports.update(policy["exports"])
        proof={"format":"mysync.native-provider-api-proof.v2",
               "source_commit":receipt["source_commit"],"source_tree":receipt["source_tree"],
               "dispatcher_sha256":"3"*64,"client_sha256":"4"*64,
               "client_header_sha256":"5"*64,"client_soname":"libmysync.so.1",
               "client_exports":sorted(exports),"selected_features":receipt["selected_features"],
               "checks":dict.fromkeys(native.COMMON_RUNTIME_CHECKS|{"actual_owned_listener_startup","single_runtime_executable"},True),
               "modes":modes}
        native.verify_provider_api_proof(proof,receipt)
        vault={**proof,"client_exports":sorted(set(exports)|native.VAULT_EXPORTS),
               "vault_checks":dict.fromkeys(native.VAULT_RUNTIME_CHECKS,True)}
        native.verify_provider_api_proof(vault,receipt)
        self.assertIn("mysync-client-vault=1",native.client_capabilities(vault))
        for check in native.VAULT_RUNTIME_CHECKS:
            altered=copy.deepcopy(vault);altered["vault_checks"][check]=False
            with self.assertRaises(ValueError):native.verify_provider_api_proof(altered,receipt)
        self.assertEqual(set(native.provider_capabilities(proof)), {
            native.PROVIDER_CAPABILITY, *(p["provider"] for p in native.MODE_POLICY.values())})
        self.assertEqual(set(native.client_capabilities(proof)), {
            "libmysync.so=1-64","mysync-client-abi=1",*(p["client"] for p in native.MODE_POLICY.values())})
        self.assertEqual(native.provider_capabilities(),[native.PROVIDER_CAPABILITY])
        for mode in modes:
            altered=copy.deepcopy(proof);del altered["modes"][mode]
            for other,policy in native.MODE_POLICY.items():
                if mode in policy.get("requires_modes",set()):altered["modes"].pop(other,None)
            native.verify_provider_api_proof(altered,receipt)
            self.assertNotIn(native.MODE_POLICY[mode]["provider"],native.provider_capabilities(altered))
        invalids=[]
        altered=copy.deepcopy(proof);altered["selected_features"].remove("desktop-native-control");invalids.append(altered)
        altered=copy.deepcopy(proof);altered["client_exports"].remove("control_portable_write");invalids.append(altered)
        altered=copy.deepcopy(proof);altered["modes"]["unsupported-mode"]={};invalids.append(altered)
        altered=copy.deepcopy(proof);altered["modes"]["folder"]["actual_folder_mode10"]=False;invalids.append(altered)
        altered=copy.deepcopy(proof);del altered["checks"]["actual_owned_listener_startup"];invalids.append(altered)
        altered=copy.deepcopy(proof);altered["client_header_sha256"]="invalid";invalids.append(altered)
        altered=copy.deepcopy(proof);del altered["modes"]["folder"];invalids.append(altered)
        altered=copy.deepcopy(proof);altered["canonical_routes"]={"wikidict":dict.fromkeys(native.CANONICAL_ROUTE_CHECKS["wikidict"],True)}
        native.verify_provider_api_proof(altered,receipt)
        altered["canonical_routes"]["wikidict"]["foreign_scope_refusal"]=False;invalids.append(altered)
        for bad in invalids:
            with self.assertRaises(ValueError): native.verify_provider_api_proof(bad,receipt)

    def test_client_library_requires_actual_bytes_soname_and_exports(self):
        from types import SimpleNamespace
        with tempfile.TemporaryDirectory() as tmp:
            lib = Path(tmp).resolve() / "libmysync.so.1.0.0"
            lib.write_bytes(b"owned synthetic library fixture")
            proof = {"client_sha256": native.sha(lib), "client_soname": "libmysync.so.1"}
            symbols = "\n".join(" 1: 0 1 FUNC GLOBAL DEFAULT 12 mysync_v1_" + name + "@@MYSYNC_1"
                                for name in sorted(native.CLIENT_ABI_EXPORTS))
            dynamic = "Library soname: [libmysync.so.1]"
            with patch.object(native.subprocess, "run", side_effect=[SimpleNamespace(stdout=dynamic),
                                                                     SimpleNamespace(stdout=symbols)]):
                native.verify_provider_client_library(lib, proof)
            with self.assertRaises(ValueError):
                native.verify_provider_client_library(lib, {**proof, "client_sha256": "0"*64})
            with self.assertRaises(FileNotFoundError):
                native.verify_provider_client_library(lib.with_name("missing"), proof)
            with patch.object(native.subprocess, "run", return_value=SimpleNamespace(stdout=dynamic.replace(".1]", ".2]"))):
                with self.assertRaises(ValueError): native.verify_provider_client_library(lib, proof)
            with patch.object(native.subprocess, "run", side_effect=[SimpleNamespace(stdout=dynamic),
                                                                     SimpleNamespace(stdout=symbols.splitlines()[0])]):
                with self.assertRaises(ValueError): native.verify_provider_client_library(lib, proof)

    def test_consumer_readiness_rejects_stale_or_partial_actual_artifacts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            identity = {"source_commit": "1"*40, "source_tree": "2"*40,
                        "dispatcher_sha256": "3"*64, "client_sha256": "4"*64}
            proof = {**identity,"format":"mysync.native-provider-api-proof.v2",
                      "client_exports":sorted(native.VAULT_EXPORTS),
                      "vault_checks":dict.fromkeys(native.VAULT_RUNTIME_CHECKS,True)}
            readiness = {"format": "mysync.native-consumer-readiness.v1", **identity, "consumers": {}}
            for name in native.KNOWN_CONSUMERS:
                package, test = root / (name + ".pkg"), root / (name + ".test")
                package.write_bytes(b"synthetic package")
                test.write_bytes(b"synthetic test receipt")
                readiness["consumers"][name] = {
                    "source_commit":"5"*40, "package_path":package.name, "package_sha256":native.sha(package),
                    "test_path":test.name, "test_sha256":native.sha(test),
                    "checks":dict.fromkeys(("direct_api", "retired_cli_absent", "actual_native_qualification",
                                            "coherent_transaction"), True)}
            native.verify_consumer_readiness(readiness, proof, root)
            with self.assertRaises(ValueError):
                native.verify_consumer_readiness(readiness,{**proof,"vault_checks":{}},root)
            for field in identity:
                with self.subTest(field=field), self.assertRaises(ValueError):
                    native.verify_consumer_readiness({**readiness, field:"f"*len(proof[field])}, proof, root)
            changed = copy.deepcopy(readiness); del changed["consumers"]["mypass"]
            with self.assertRaises(ValueError): native.verify_consumer_readiness(changed, proof, root)
            partial=copy.deepcopy(readiness);partial["format"]="mysync.native-consumer-readiness.v2"
            partial["deferred"]={"mypass":"Separate owner is migrating the vault interface"}
            del partial["consumers"]["mypass"]
            self.assertEqual(native.verify_consumer_readiness(partial,proof,root),(set(native.KNOWN_CONSUMERS)-{"mypass"},{"mypass"}))
            double=copy.deepcopy(partial);double["deferred"]["myfm"]="Not qualified"
            with self.assertRaises(ValueError):native.verify_consumer_readiness(double,proof,root)
            changed = copy.deepcopy(readiness); changed["consumers"]["myfm"]["checks"]["coherent_transaction"] = False
            with self.assertRaises(ValueError): native.verify_consumer_readiness(changed, proof, root)
            changed = copy.deepcopy(readiness); changed["consumers"]["mykb"]["test_path"] = "../outside"
            with self.assertRaises(ValueError): native.verify_consumer_readiness(changed, proof, root)
            (root / "myfm.pkg").write_bytes(b"changed")
            with self.assertRaises(ValueError): native.verify_consumer_readiness(readiness, proof, root)

    def test_ordinary_build_needs_no_private_release_receipt(self):
        from types import SimpleNamespace
        args = SimpleNamespace(provider_api_proof=None, provider_client_library=None,
                               consumer_readiness=None, consumer_artifacts=None)
        self.assertEqual(native.qualification_flags({}, args), (False, False))
        args.provider_api_proof = Path("proof")
        with self.assertRaises(ValueError): native.qualification_flags({"provider_api_proof_sha256":"1"*64}, args)
        args.provider_client_library = Path("library")
        self.assertEqual(native.qualification_flags({"provider_api_proof_sha256":"1"*64}, args), (True, False))
        args.consumer_readiness = Path("readiness")
        with self.assertRaises(ValueError): native.qualification_flags({"provider_api_proof_sha256":"1"*64,
                         "consumer_readiness_sha256":"2"*64}, args)
        args.consumer_artifacts = Path("artifacts")
        self.assertEqual(native.qualification_flags({"provider_api_proof_sha256":"1"*64,
                         "consumer_readiness_sha256":"2"*64}, args), (True, True))

    def test_selected_product_graph_no_full_workspace_metadata(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve(); vendor=root/"vendor";vendor.mkdir()
            ident=f"path+file://{root}#0.1.0"
            flags=sorted(native.UNIFIED_FEATURES)
            (root/"Cargo.toml").write_text("[package]\nname='centeral'\nversion='0.1.0'\nlicense='MIT'\n[features]\n"+"\n".join(f"{f}=[]" for f in flags))
            (root/"Cargo.lock").write_text("[[package]]\nname='centeral'\nversion='0.1.0'\n")
            target={"name":"mysync","kind":["bin"],"required-features":["desktop-owned-data"],"src_path":str(root/"src/bin/mysync.rs")}
            metadata={"workspace_root":str(root),"packages":[{"id":ident,"name":"centeral","source":None,"manifest_path":str(root/"Cargo.toml"),"targets":[target]}],"resolve":None}
            artifact={"reason":"compiler-artifact","package_id":ident,"manifest_path":str(root/"Cargo.toml"),"features":flags,"target":target,"profile":{"test":False}}
            tree=f"centeral v0.1.0 ({root})|"+",".join(flags)+"\n"
            def stream(row):return json.dumps(row)+"\n"+json.dumps({"reason":"build-finished","success":True})+"\n"
            with patch.object(native,"ROOT",root):
                selected, _, bins = native.selected_product_graph(metadata,vendor,tree,stream(artifact))
                self.assertEqual([p["name"] for p in selected],["centeral"])
                self.assertEqual(list(bins),["mysync"])
                with self.assertRaises(ValueError): native.selected_product_graph(metadata,vendor,tree,stream({**artifact,"features":flags[:-1]}))
                with self.assertRaises(ValueError): native.selected_product_graph(metadata,vendor,tree,stream({**artifact,"package_id":"path+file:///wrong#0.1.0"}))

    def test_unified_host_native_release_requires_exact_cargo_host_evidence(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp).resolve()
            release = target / "release"
            release.mkdir()
            executable = release / "mysync"
            executable.write_bytes(b"owned executable fixture")
            info = target / ".rustc_info.json"
            host = {"rustc_fingerprint": 1, "outputs": {"version": {
                "success": True, "code": 0, "stdout": "rustc test\nhost: " + native.TARGET + "\n"}}}
            info.write_text(json.dumps(host))
            row = {"profile": {"opt_level":"3", "debug_assertions":False, "test":False},
                   "executable":str(executable), "filenames":[str(executable)]}
            receipt = {"binaries":{"mysync":{"sha256":native.sha(executable)}},
                       "native_host_info_sha256":native.sha(info)}
            with patch.object(native, "elf_role") as role:
                self.assertEqual(native.verify_unified_release_executable(row, receipt, info), executable)
                role.assert_called_once_with(executable, library=False)
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(row, receipt, None)
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(row, {"binaries":receipt["binaries"]}, None)
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(row, receipt, release / ".rustc_info.json")
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable({**row,"filenames":[]}, receipt, info)
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(row, {**receipt,"native_host_info_sha256":"0"*64}, info)
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(row, {**receipt,"binaries":{"mysync":{"sha256":"0"*64}}}, info)
                duplicate = copy.deepcopy(host)
                duplicate["outputs"]["duplicate"] = duplicate["outputs"]["version"]
                info.write_text(json.dumps(duplicate))
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(row, {**receipt,"native_host_info_sha256":native.sha(info)}, info)
                host["outputs"]["version"]["stdout"] = "rustc test\nhost: aarch64-unknown-linux-gnu\n"
                info.write_text(json.dumps(host))
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(row, {**receipt,"native_host_info_sha256":native.sha(info)}, info)
                explicit = target / native.TARGET / "release"
                explicit.mkdir(parents=True)
                normal = explicit / "mysync"
                normal.write_bytes(executable.read_bytes())
                explicit_row = {**row,"executable":str(normal),"filenames":[str(normal)]}
                self.assertEqual(native.verify_unified_release_executable(explicit_row, {"binaries":receipt["binaries"]}, None),normal)
                with self.assertRaises(ValueError):
                    native.verify_unified_release_executable(explicit_row, receipt, info)

    def test_postlink_actual_raw_and_final_load_identity_and_receipt(self):
        import struct
        from types import SimpleNamespace
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve();raw=root/"raw";final=root/"final"
            def synthetic(length,shoff):
                data=bytearray(length);data[:7]=b"\x7fELF\x02\x01\x01"
                struct.pack_into("<HHIQQQIHHHHHH",data,16,3,62,1,192,64,shoff,0,64,56,2,64,3,2)
                struct.pack_into("<IIQQQQQQ",data,64,1,5,0,0,0,256,256,4096)
                struct.pack_into("<IIQQQQQQ",data,120,3,4,192,192,192,16,16,1)
                data[192:208]=b"synthetic-loader"
                return data
            r=synthetic(384,320);f=synthetic(320,256)
            raw.write_bytes(r);final.write_bytes(f)
            self.assertEqual(native.postlink_load_identity(raw),native.postlink_load_identity(final))
            real_sha=native.sha;tool="9"*64
            truth={"program_headers_exact","normalized_elf_header_exact","dynamic_table_exact","dynamic_symbols_exact",
                   "version_requirements_exact","notes_exact","loader_dependencies_exact","final_symtab_absent",
                   "final_strtab_absent","final_debug_absent","final_dynsym_present","relr_exact"}
            proof={**dict.fromkeys(truth,True),"format":"mysync.normal-postlink-strip.v1",
                   "raw_sha256":real_sha(raw),"raw_bytes":len(r),"final_sha256":real_sha(final),"final_bytes":len(f),
                   "build_id":"a"*40,"loadable_segments_exact":native.postlink_load_identity(raw)[2],
                   "strip_tool_sha256":tool,"strip_command":["/usr/bin/strip","--strip-all","owned-copy-only"]}
            features=sorted(native.UNIFIED_FEATURES|native.SPECIALIZED_SOURCE_FEATURES)
            receipt={"source_commit":"b"*40,"source_tree":"c"*40,"binaries":{"mysync":{"sha256":real_sha(final),"bytes":len(f)}},
                     "post_link_strip_proof_sha256":"d"*64,"native_host_info_sha256":"e"*64,"selected_features":features}
            release={"format":"mysync.normal-cgu8-final.v1","source_commit":receipt["source_commit"],"source_tree":receipt["source_tree"],
                     "raw_executable":"/build/release/mysync","raw_sha256":proof["raw_sha256"],"raw_bytes":len(r),
                     "final_sha256":proof["final_sha256"],"final_bytes":len(f),"final_build_id":proof["build_id"],
                     "final_strip_proof_sha256":receipt["post_link_strip_proof_sha256"],"host_info_sha256":receipt["native_host_info_sha256"],
                     "features":features,"actual_cargo_success":True,"cargo_fresh":False,"original_wrapper_terminal":1,
                     "final_symbols_stripped":True,"runtime_loadable_bytes_equal":True,"raw_manifest_sha256":"f"*64,
                     "profile_override":"profile.release.package.centeral.codegen-units=8",
                     "root_rustc_flags":{"centeral":["-C opt-level=3","-C codegen-units=8","-C strip=debuginfo","-C linker-plugin-lto"],
                                         "mysync":["-C opt-level=3","-C codegen-units=8","-C strip=debuginfo","-C lto=thin","-C link-arg=-Wl,-z,pack-relative-relocs"]}}
            row={"executable":release["raw_executable"]}
            def sha_mock(path):
                return tool if path==Path("/usr/bin/strip") else real_sha(path)
            def readelf(args,**kwargs):
                flag=args[1];path=Path(args[-1])
                data={"-SW":" .dynsym "+(" .symtab " if path==raw else ""),
                      "-dW":"(RELR) (RELRSZ) (RELRENT)","--dyn-syms":"exact dynamic symbols",
                      "-nW":"Build ID: "+"a"*40,"-VW":"GLIBC_ABI_DT_RELR"}[flag]
                return SimpleNamespace(stdout=data)
            with patch.object(native,"sha",side_effect=sha_mock),patch.object(native.subprocess,"run",side_effect=readelf):
                native.verify_postlink_strip(raw,final,proof,release,receipt,row)
                for changed in ({"raw_sha256":"0"*64},{"final_sha256":"0"*64},{"strip_tool_sha256":"0"*64},
                                {"program_headers_exact":False},{"build_id":"0"*40}):
                    with self.subTest(changed=changed),self.assertRaises(ValueError):
                        native.verify_postlink_strip(raw,final,{**proof,**changed},release,receipt,row)
                for changed in ({"source_commit":"0"*40},{"source_tree":"0"*40},{"final_strip_proof_sha256":"0"*64},
                                {"host_info_sha256":"0"*64},{"profile_override":"global-cgu8"}):
                    with self.subTest(changed=changed),self.assertRaises(ValueError):
                        native.verify_postlink_strip(raw,final,proof,{**release,**changed},receipt,row)
                # Attacker rehashes a changed final loadable byte and updates every
                # final SHA claim; independent actual PT_LOAD proof still rejects.
                f[220]=1;final.write_bytes(f);bad_sha=real_sha(final)
                bad_receipt={**receipt,"binaries":{"mysync":{"sha256":bad_sha,"bytes":len(f)}}}
                with self.assertRaisesRegex(ValueError,"runtime load bytes"):
                    native.verify_postlink_strip(raw,final,{**proof,"final_sha256":bad_sha},
                        {**release,"final_sha256":bad_sha},bad_receipt,row)

    def test_postlink_raw_manifest_actual_cargo_row_flags_terminal_and_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve();record=root/"record";record.mkdir()
            target=root/"target";(target/"release").mkdir(parents=True)
            raw=target/"release/mysync";raw.write_bytes(b"raw fixture")
            host=target/".rustc_info.json";host.write_text("host probe fixture")
            features=sorted(native.UNIFIED_FEATURES|native.SPECIALIZED_SOURCE_FEATURES)
            row={"reason":"compiler-artifact","target":{"name":"mysync"},"executable":"/build/release/mysync",
                 "fresh":False,"profile":{"test":False,"opt_level":"3"},"features":features}
            flags={"centeral":["-C opt-level=3","-C codegen-units=8","-C strip=debuginfo","-C linker-plugin-lto"],
                   "mysync":["-C opt-level=3","-C codegen-units=8","-C strip=debuginfo","-C lto=thin","-C link-arg=-Wl,-z,pack-relative-relocs"]}
            for name in native.POSTLINK_RAW_FILES:(record/name).write_text("fixture")
            (record/"terminal").write_text("1\n")
            for name in ("source-before","source-after-final"):(record/name).write_text("exact source "+"b"*40+": 1 tracked blobs, 1 bytes\n")
            (record/"normal-release.stderr").write_text("".join("Running `/toolchain/bin/rustc --crate-name "+name+" "+" ".join(v)+"`\n" for name,v in flags.items()))
            (record/"normal-release-artifacts.jsonl").write_text(json.dumps(row)+"\n"+json.dumps({"reason":"build-finished","success":True})+"\n")
            actual={"format":"mysync.normal-cgu8-raw.v1","source_commit":"b"*40,"source_tree":"c"*40,
                    "raw_executable":row["executable"],"raw_sha256":native.sha(raw),"raw_bytes":raw.stat().st_size,
                    "raw_build_id":"a"*40,"cargo_success":True,"cargo_fresh":False,"normal_wrapper_terminal":1,
                    "raw_symtab_present":True,"raw_dynsym_present":True,"actual_features":features,
                    "host_info_sha256":native.sha(host),"profile_override":"profile.release.package.centeral.codegen-units=8",
                    "root_rustc_flags":flags,"cached_dependency_artifacts":184,"raw_loader_sha256":native.sha(record/"raw-loader.txt")}
            (record/"raw-actual-release.json").write_text(json.dumps(actual))
            manifest=record/"raw.sha256"
            def seal():
                manifest.write_text("".join(native.sha(record/name)+"  "+name+"\n" for name in sorted(native.POSTLINK_RAW_FILES))
                    +native.sha(raw)+"  /actual/producer/target/release/mysync\n"
                    +native.sha(host)+"  /actual/producer/target/.rustc_info.json\n")
            def bind():
                receipt={"source_commit":"b"*40,"source_tree":"c"*40,"selected_features":features,
                         "post_link_raw_manifest_sha256":native.sha(manifest),"native_host_info_sha256":native.sha(host),
                         "metadata_sha256":native.sha(record/"normal-metadata.json"),
                         "production_tree_sha256":native.sha(record/"normal-feature-tree.txt"),
                         "release_artifacts_sha256":native.sha(record/"normal-release-artifacts.jsonl")}
                release={"format":"mysync.normal-cgu8-final.v1","raw_manifest_sha256":native.sha(manifest),"raw_sha256":native.sha(raw),"raw_bytes":raw.stat().st_size,
                         "final_build_id":"a"*40,"profile_override":actual["profile_override"],"root_rustc_flags":flags,
                         "cached_dependency_artifacts":184}
                return receipt,release
            seal();receipt,release=bind()
            native.verify_postlink_provenance(raw,manifest,release,receipt,row,host)
            with self.assertRaises(ValueError):native.verify_postlink_provenance(raw,manifest,release,receipt,{**row,"fresh":True},host)
            with self.assertRaises(ValueError):native.verify_postlink_provenance(raw,manifest,{**release,"raw_manifest_sha256":"0"*64},receipt,row,host)
            (record/"terminal").write_text("0\n");seal();bad_receipt,bad_release=bind()
            with self.assertRaisesRegex(ValueError,"terminal/source"):
                native.verify_postlink_provenance(raw,manifest,bad_release,bad_receipt,row,host)
            (record/"terminal").write_text("1\n")
            (record/"raw-actual-release.json").write_text(json.dumps({**actual,"source_tree":"0"*40}))
            seal();bad_receipt,bad_release=bind()
            with self.assertRaisesRegex(ValueError,"raw receipt"):
                native.verify_postlink_provenance(raw,manifest,bad_release,bad_receipt,row,host)
            (record/"raw-actual-release.json").write_text(json.dumps(actual));seal()
            (record/"normal-release.stderr").write_text("forged flags")
            bad_receipt,bad_release=bind()
            with self.assertRaises(ValueError):native.verify_postlink_provenance(raw,manifest,bad_release,bad_receipt,row,host)

    def test_postlink_v2_actual_producer_schema_source_and_drift(self):
        import hashlib
        def oid(kind,data):
            return hashlib.sha1(kind+b" "+str(len(data)).encode()+b"\0"+data).hexdigest()
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve();record=root/"record";record.mkdir()
            plan=record/"producer-plan";plan.mkdir();source=root/"source";source.mkdir()
            target=root/"target";(target/"release").mkdir(parents=True)
            raw=target/"release/mysync";raw.write_bytes(b"raw fixture")
            host=target/".rustc_info.json";host.write_text("host probe fixture")
            file=source/"a";file.write_bytes(b"source bytes")
            blob=oid(b"blob",file.read_bytes());tree=oid(b"tree",b"100644 a\0"+bytes.fromhex(blob))
            commit_bytes=b"tree "+tree.encode()+b"\n\nfixture\n";commit=oid(b"commit",commit_bytes)
            (record/"source-tracked-tree").write_bytes(b"100644 blob "+blob.encode()+b"\ta\0")
            (record/"source-commit-object").write_bytes(commit_bytes)
            features=sorted(native.UNIFIED_FEATURES|native.SPECIALIZED_SOURCE_FEATURES)
            row={"reason":"compiler-artifact","target":{"name":"mysync"},"executable":"/build/release/mysync",
                 "fresh":False,"profile":{"test":False,"opt_level":"3"},"features":features}
            flags={"centeral":["-C opt-level=3","-C codegen-units=8","-C strip=debuginfo","-C linker-plugin-lto"],
                   "mysync":["-C opt-level=3","-C codegen-units=8","-C strip=debuginfo","-C lto=thin","-C link-arg=-Wl,-z,pack-relative-relocs"]}
            for name in native.POSTLINK_V2_ORIGINAL_RESULTS:
                (record/name).write_text(name)
            (record/"terminal").write_text("1\n")
            (record/"memory-before").write_text("oom 0\n");(record/"memory-after").write_text("oom 0\n")
            (record/"peak-after").write_text("12\n0\n0\n")
            (record/"swap-before").write_text("pswpout 10\n");(record/"swap-after").write_text("pswpout 13\n")
            watch={"stop_reason":"","page_bytes":4096}
            (record/"watcher.json").write_text(json.dumps(watch))
            (record/"swap-report.json").write_text(json.dumps({"watcher":watch,"global_before":10,"global_after":13,"global_delta_pages":3,"global_delta_bytes":12288}))
            (record/"normal-release-artifacts.jsonl").write_text(json.dumps(row)+"\n"+json.dumps({"reason":"build-finished","success":True})+"\n")
            (record/"normal-release.stderr").write_text("".join("Running `/toolchain/bin/rustc --crate-name "+n+" "+" ".join(f)+"`\n" for n,f in flags.items()))
            (record/"raw-loader.txt").write_text("loader")
            for name in native.POSTLINK_V2_PLAN_FILES:(plan/name).write_text(name)
            (plan/"graph.txt").write_bytes((record/"normal-feature-tree.txt").read_bytes())
            (plan/"strict.sha256").write_text("".join(native.sha(plan/n)+"  "+n+"\n" for n in sorted(native.POSTLINK_V2_PLAN_FILES)))
            (record/"producer-raw.sha256").write_text("".join(native.sha(record/n)+"  results/"+n+"\n" for n in sorted(native.POSTLINK_V2_ORIGINAL_RESULTS))
                +native.sha(raw)+"  target/release/mysync\n"+native.sha(host)+"  target/.rustc_info.json\n")
            actual={"format":"mysync.normal-cgu8-raw.v2","source_commit":commit,"source_tree":tree,
                    "raw_executable":row["executable"],"raw_sha256":native.sha(raw),"raw_bytes":raw.stat().st_size,"raw_build_id":"a"*40,
                    "cargo_success":True,"cargo_fresh":False,"normal_wrapper_terminal":1,"raw_symtab_present":True,
                    "raw_dynsym_present":True,"actual_features":features,"host_info_sha256":native.sha(host),
                    "profile_override":"profile.release.package.centeral.codegen-units=8","root_rustc_flags":flags,
                    "cached_dependency_artifacts":0,"raw_loader_sha256":native.sha(record/"raw-loader.txt"),
                    "producer_raw_manifest_sha256":native.sha(record/"producer-raw.sha256"),
                    "producer_plan_sha256":native.sha(plan/"strict.sha256"),
                    "source_tracked_tree_sha256":native.sha(record/"source-tracked-tree")}
            (record/"raw-actual-release.json").write_text(json.dumps(actual))
            manifest=record/"raw.sha256"
            def seal(missing=None,duplicate=None):
                manifest.write_text("".join(native.sha(record/n)+"  "+n+"\n" for n in sorted(native.POSTLINK_RAW_FILES_V2) if n!=missing)
                    +native.sha(raw)+"  /actual/producer/target/release/mysync\n"+native.sha(host)+"  /actual/producer/target/.rustc_info.json\n"
                    +(native.sha(record/duplicate)+"  "+duplicate+"\n" if duplicate else ""))
                receipt={"source_commit":commit,"source_tree":tree,"selected_features":features,
                         "post_link_raw_manifest_sha256":native.sha(manifest),"native_host_info_sha256":native.sha(host),
                         "metadata_sha256":native.sha(record/"normal-metadata.json"),"production_tree_sha256":native.sha(record/"normal-feature-tree.txt"),
                         "release_artifacts_sha256":native.sha(record/"normal-release-artifacts.jsonl")}
                release={"format":"mysync.normal-cgu8-final.v1","raw_manifest_sha256":native.sha(manifest),"raw_sha256":native.sha(raw),"raw_bytes":raw.stat().st_size,
                         "final_build_id":"a"*40,"profile_override":actual["profile_override"],"root_rustc_flags":flags,"cached_dependency_artifacts":0}
                return receipt,release
            def verify(receipt,release):
                native.verify_postlink_provenance(raw,manifest,release,receipt,row,host)
            with patch.object(native,"ROOT",source):
                receipt,release=seal();verify(receipt,release)
                for missing,duplicate in (("watcher.json",None),(None,"terminal")):
                    with self.assertRaises(ValueError):verify(*seal(missing,duplicate))
                receipt,release=seal()
                with self.assertRaises(ValueError):verify({**receipt,"source_tree":"0"*40},release)
                file.write_bytes(b"changed")
                with self.assertRaises(ValueError):verify(receipt,release)
                file.write_bytes(b"source bytes")
                (record/"normal-release.stderr").write_text("forged flags")
                with self.assertRaises(ValueError):verify(*seal())

    def test_postlink_never_passes_final_hash_as_actual_cargo_raw(self):
        with tempfile.TemporaryDirectory() as tmp:
            target=Path(tmp).resolve()/native.TARGET/"release";target.mkdir(parents=True)
            raw=target/"mysync";raw.write_bytes(b"raw executable fixture")
            final=Path(tmp).resolve()/"final";final.write_bytes(b"final executable fixture")
            row={"profile":{"opt_level":"3","debug_assertions":False,"test":False},"executable":str(raw),"filenames":[str(raw)]}
            receipt={"binaries":{"mysync":{"sha256":native.sha(final)}}}
            with patch.object(native,"elf_role"),patch.object(native,"verify_postlink_strip") as verify,patch.object(native,"verify_postlink_provenance") as provenance:
                with self.assertRaisesRegex(ValueError,"Cargo production artifact"):
                    native.verify_unified_release_executable(row,receipt,None)
                proof={"raw_sha256":native.sha(raw)};release={};manifest=Path(tmp).resolve()/"raw.sha256"
                self.assertEqual(native.verify_unified_release_executable(row,receipt,None,(proof,release,manifest),final),raw)
                provenance.assert_called_once_with(raw,manifest,release,receipt,row,None)
                verify.assert_called_once_with(raw,final,proof,release,receipt,row)
                with self.assertRaises(ValueError):native.verify_unified_release_executable(row,receipt,None,(proof,release,manifest))
                with self.assertRaises(ValueError):native.verify_unified_release_executable(row,receipt,None,({"raw_sha256":native.sha(final)},release,manifest),final)

    def test_host_native_release_rejects_wrong_elf_machine_even_with_matching_hash(self):
        import struct
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp).resolve()
            release = target / "release"
            release.mkdir()
            executable = release / "mysync"
            # Synthetic ELF64 LE header, AArch64 machine, impossible for this package.
            header = bytearray(64)
            header[:7] = b"\x7fELF\x02\x01\x01"
            struct.pack_into("<HH", header, 16, 3, 183)
            executable.write_bytes(header)
            info = target / ".rustc_info.json"
            info.write_text(json.dumps({"rustc_fingerprint":1,"outputs":{"host":{
                "success":True,"code":0,"stdout":"rustc test\nhost: "+native.TARGET+"\n"}}}))
            row = {"profile":{"opt_level":"3","debug_assertions":False,"test":False},
                   "executable":str(executable),"filenames":[str(executable)]}
            receipt = {"binaries":{"mysync":{"sha256":native.sha(executable)}},
                       "native_host_info_sha256":native.sha(info)}
            with self.assertRaisesRegex(ValueError,"Invalid native ELF program table"):
                native.verify_unified_release_executable(row,receipt,info)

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
            self.assertIn("ExecStart=/usr/bin/mysync wake",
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

    def test_actual_collector_content_addressed_notices_preserve_all_attribution(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            common = b"Owned fixture permission text.\n" * 2000
            packages = []
            for name, license_expression in (("fixture-one", "MIT"), ("fixture-two", "MIT OR Apache-2.0")):
                directory = root / name
                directory.mkdir()
                (directory / "Cargo.toml").write_text("[package]\nname='"+name+"'\n")
                (directory / "LICENSE").write_bytes(common)
                (directory / "NOTICE").write_bytes(("Original attribution: " + name).encode())
                packages.append({"name":name,"version":"0.1.0","id":name+" 0.1.0",
                    "license":license_expression,"license_file":None,"source":"registry+https://github.com/rust-lang/crates.io-index",
                    "manifest_path":str(directory/"Cargo.toml")})
            collector = native.load_collector()
            legacy, dedup = root / "legacy", root / "dedup"
            collector.package_selected_dependency_notices(packages, legacy)
            collector.package_selected_dependency_notices(packages, dedup, content_addressed=True)
            baseline = json.loads((legacy / "share/dependency-notices.json").read_text())
            updated = json.loads((dedup / "share/dependency-notices.json").read_text())
            old_paths = {f["path"]: (r["name"], r["license_expression"], r["source"], f["sha256"])
                         for r in baseline for f in r["files"]}
            new_paths = {f["original_path"]: (r["name"], r["license_expression"], r["source"], f["sha256"])
                         for r in updated for f in r["files"]}
            self.assertEqual(old_paths, new_paths)
            self.assertEqual(len({f["path"] for r in updated for f in r["files"]}), 3)
            def allocated(directory):
                return sum(p.stat().st_blocks * 512 for p in directory.rglob("*") if p.is_file())
            old_allocated = allocated(legacy)
            old_archive = root / "old-notice-payload.tar.gz"
            native.make_payload_archive(legacy, old_archive)
            payload = root / "payload"
            licenses = payload / "usr/share/licenses/itsmesamey.mysync"
            native.relocate_notices(dedup, licenses, content_addressed=True)
            new_allocated = allocated(payload)
            self.assertLess(new_allocated, old_allocated)
            archive = root / "notice-payload.tar.gz"
            native.make_payload_archive(payload, archive)
            print(f"NOTICE_FIXTURE allocated={old_allocated}->{new_allocated} bytes, archives={old_archive.stat().st_size}->{archive.stat().st_size} bytes")
            expanded = root / "expanded"
            expanded.mkdir()
            with tarfile.open(archive, "r:gz") as stream:
                stream.extractall(expanded, filter="data")
            out = expanded / "payload/usr/share/licenses/itsmesamey.mysync"
            if not out.exists(): out = expanded / "usr/share/licenses/itsmesamey.mysync"
            for record in updated:
                for ref in record["files"]:
                    self.assertEqual(ref["original_filename"], Path(ref["original_path"]).name.split("-",1)[1])
                    self.assertEqual((out/ref["path"]).read_bytes(), (legacy/ref["original_path"]).read_bytes())
                    self.assertEqual(native.sha(out/ref["path"]), ref["sha256"])
            self.assertEqual(len(list((out/"share/dependency-notices/sha256").iterdir())), 3)
            # Identical text may be shared, but each original attribution must remain unique.
            tampered = copy.deepcopy(updated)
            tampered[1]["files"][0]["original_path"] = tampered[0]["files"][0]["original_path"]
            (out/"share/dependency-notices.json").write_text(json.dumps(tampered))
            with self.assertRaises(ValueError):
                native.relocate_notices(out, root/"bad-output", content_addressed=True)

    def test_private_local_profile_waives_only_explicit_owner_license(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp).resolve(); root = fixture/"mysync"; root.mkdir()
            own = b"Owner's MIT grant exact text"
            (root/"LICENSE").write_bytes(own)
            (root/"NOTICE").write_bytes(b"Attribution remains")
            (root/"THIRD_PARTY_LICENSES.md").write_bytes(b"Imported grants and notices remain")
            (root/"Cargo.toml").write_text("[package]\nname='centeral'\n")
            own_sdk=root/"crates/centeral-sdk"; own_sdk.mkdir(parents=True)
            (own_sdk/"Cargo.toml").write_text("[package]\nname='centeral-sdk'\n")
            imported=fixture/"registry/other-mit"; imported.mkdir(parents=True)
            (imported/"Cargo.toml").write_text("[package]\nname='other-mit'\n")
            # Even identical text bytes from a different owner/path retain attribution and license.
            (imported/"LICENSE").write_bytes(own)
            (imported/"NOTICE").write_bytes(b"Third-party attribution")
            companion=fixture/"centeralsync"; companion.mkdir()
            (companion/"Cargo.toml").write_text("[package]\nname='centeralsync'\n")
            (companion/"LICENSE").write_bytes(b"Exact separate GPL grant")
            (companion/"NOTICE").write_bytes(b"Separate companion notice")
            def package(name, directory, license_expr, source=None):
                return {"id":name+" 1.0.0","name":name,"version":"1.0.0","source":source,
                        "manifest_path":str(directory/"Cargo.toml"),"license":license_expr,"license_file":None}
            packages=[package("centeral",root,"MIT"),package("centeral-sdk",own_sdk,"MIT"),
                      package("other-mit",imported,"MIT","registry+https://github.com/rust-lang/crates.io-index"),
                      package("centeralsync",companion,"GPL-3.0-only")]
            collector=native.load_collector(); collector.ROOT=root
            public, local = fixture/"public", fixture/"local"
            collector.package_project_notices(public)
            collector.package_project_notices(local,local_package=True)
            collector.package_selected_dependency_notices(packages,public,content_addressed=True)
            collector.package_selected_dependency_notices(packages,local,content_addressed=True,local_package=True)
            self.assertEqual((public/"share/LICENSE").read_bytes(),own)
            self.assertFalse((local/"share/LICENSE").exists())
            for name in ("NOTICE","THIRD_PARTY_LICENSES.md"):
                self.assertEqual((public/"share"/name).read_bytes(),(local/"share"/name).read_bytes())
            default_rows=json.loads((public/"share/dependency-notices.json").read_text())
            local_rows=json.loads((local/"share/dependency-notices.json").read_text())
            for a,b in zip(default_rows,local_rows):
                self.assertEqual(a["name"],b["name"]);self.assertEqual(a["license_expression"],b["license_expression"])
                expected=[f for f in a["files"] if not (a["name"] in ("centeral","centeral-sdk") and f["original_filename"]=="LICENSE")]
                self.assertEqual(b["files"],expected)
                for f in expected:self.assertEqual((public/f["path"]).read_bytes(),(local/f["path"]).read_bytes())
            other=next(r for r in local_rows if r["name"]=="other-mit")
            self.assertEqual((local/next(f["path"] for f in other["files"] if f["original_filename"]=="LICENSE")).read_bytes(),own)
            # Source/license metadata isn't changed by staging.
            self.assertEqual((root/"LICENSE").read_bytes(),own)

    def test_local_app_external_store_only_when_explicit(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent) as tmp:
            root=Path(tmp); output=root/"package-output"; payload=output/"payload"
            notices=payload/"usr/share/licenses/itsmesamey.mysync"; notices.mkdir(parents=True)
            f=notices/"APACHE"; f.write_bytes(b"Exact imported grant")
            store=root/"durable-store"
            self.assertIsNone(native.externalize_local_notices(False,payload,notices,str(store),output))
            self.assertIsNone(native.externalize_local_notices(True,payload,notices,None,output))
            self.assertTrue(f.is_file());self.assertFalse(store.exists())
            record=native.externalize_local_notices(True,payload,notices,str(store),output)
            self.assertFalse(notices.exists())
            row=json.loads((store/record).read_text())["files"][0]
            self.assertEqual(row["path"],"usr/share/licenses/itsmesamey.mysync/APACHE")
            self.assertEqual(gzip.decompress((store/row["object"]).read_bytes()),b"Exact imported grant")

    def test_unified_local_notice_receipt_public_after_private_umask(self):
        # Reproduce the actual local-package path: the external notice store
        # removes the whole license directory before the manifest is written.
        old_umask = os.umask(0o077)
        try:
            with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent) as tmp:
                root = Path(tmp); output = root / "package-output"; payload = output / "payload"
                notices = payload / "usr/share/licenses/itsmesamey.mysync"
                notices.mkdir(parents=True)
                (notices / "APACHE").write_bytes(b"Exact imported grant")
                store = root / "durable-store"
                record = native.externalize_local_notices(True, payload, notices, str(store), output)
                self.assertFalse(notices.exists())
                native.normalize_unified_payload_directories(payload)
                manifest = notices / "payload-manifest.json"
                manifest.write_bytes(b"exact public receipt")
                manifest.chmod(0o644)
                archive = output / "payload.tar.gz"
                native.make_payload_archive(payload, archive)
                with tarfile.open(archive) as packed:
                    for row in packed.getmembers():
                        if row.isdir(): self.assertEqual(row.mode, 0o755, row.name)
                    member = packed.getmember("payload/usr/share/licenses/itsmesamey.mysync/payload-manifest.json")
                    self.assertEqual(member.mode, 0o644)
                    self.assertEqual(packed.extractfile(member).read(), b"exact public receipt")
                row = json.loads((store / record).read_text())["files"][0]
                self.assertEqual(gzip.decompress((store / row["object"]).read_bytes()), b"Exact imported grant")
                self.assertEqual(stat.S_IMODE(store.stat().st_mode), 0o700)
                self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o700)
        finally:
            os.umask(old_umask)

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
            (root / "desc").write_text("%NAME%\nitsmesamey.mysync\n\n%VERSION%\n0.1.0-3\n")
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
        (root/"desc").write_text(f"%NAME%\nitsmesamey.mysync\n\n%VERSION%\n{version}\n")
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


class WarmV3OriginalMappingTests(unittest.TestCase):
    def fixture(self):
        digest="ab"*32;root=native.V3_PRODUCER_PATH
        rows={"../strict.sha256":digest,"../actual-preflight/strict.sha256":digest,
            **{k:v[1] for k,v in native.V3_ORIGINAL_ROLES.items()},
            root+"/target-upper/release/mysync":digest}
        rows.update({root+"/actual/"+x:digest for x in native.POSTLINK_V3_RESULTS})
        rows.update({("./"+x):digest for x in native.POSTLINK_V3_GUARD})
        return rows
    def test_exact_original_warm_mapping(self):
        rows=self.fixture();mapped=native.warm_v3_original_mapping(rows)
        self.assertEqual(mapped["@raw"],"ab"*32)
        self.assertEqual(len(mapped),33)
    def test_missing_and_extra_original_rows_refused(self):
        rows=self.fixture()
        for key in (native.V3_PRODUCER_PATH+"/actual/terminal","../strict.sha256"):
            bad=rows.copy();del bad[key]
            with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)
        bad=rows.copy();bad[native.V3_PRODUCER_PATH+"/actual/extra.log"]="ab"*32
        with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)
    def test_duplicate_role_and_cross_producer_refused(self):
        rows=self.fixture();bad=rows.copy();bad["../../other/strict.sha256"]="ab"*32
        with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)
        bad=rows.copy();del bad[native.V3_PRODUCER_PATH+"/actual/terminal"];bad["../../other/actual/terminal"]="ab"*32
        with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)
    def test_original_role_path_aliases_refused(self):
        rows=self.fixture();root=native.V3_PRODUCER_PATH
        for normal,alias in ((root+"/actual/terminal",root+"/actual//terminal"),
            (root+"/actual/terminal",root+"/actual/./terminal"),("./child-terminal","child-terminal")):
            bad=rows.copy();bad[alias]=bad.pop(normal)
            with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)
    def test_exact_role_digest_and_cross_schema_refused(self):
        rows=self.fixture()
        for key in native.V3_ORIGINAL_ROLES:
            bad=rows.copy();bad[key]="00"*32
            with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)
        old="mysync.normal-cgu8-final.v1";new="mysync.normal-cgu8-final.v3"
        for inventory,expected in ((native.POSTLINK_RAW_FILES,"v1"),(native.POSTLINK_RAW_FILES_V2,"v2")):
            self.assertEqual(native.postlink_inventory_schema(inventory,old),expected)
            with self.assertRaises(ValueError):native.postlink_inventory_schema(inventory,new)
        self.assertEqual(native.postlink_inventory_schema(native.POSTLINK_RAW_FILES_V3,new),"v3")
        with self.assertRaises(ValueError):native.postlink_inventory_schema(native.POSTLINK_RAW_FILES_V3,old)
    def test_absolute_and_unknown_prior_role_refused(self):
        rows=self.fixture();bad=rows.copy();bad["/tmp/raw"]="ab"*32
        with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)
        bad=rows.copy();del bad[next(k for k,v in native.V3_ORIGINAL_ROLES.items() if v[0]=="prior-focused-actual.sha256")];bad["../../prior-focused/unknown/actual.sha256"]="ab"*32
        with self.assertRaises(ValueError):native.warm_v3_original_mapping(bad)


class WarmV4CurrentMappingTests(unittest.TestCase):
    def test_exact_current_ordinary_guard_manifest_roles(self):
        rows={k:"a"*64 for k in native.POSTLINK_V4_RESULTS|{"../guardian.sha256","target-upper/release/mysync"}}
        out=native.warm_v4_original_mapping(rows)
        self.assertEqual(out["producer-plan/guardian.sha256"],"a"*64)
        self.assertEqual(out["@raw"],"a"*64)
        self.assertEqual(set(out),native.POSTLINK_V4_RESULTS|{"producer-plan/guardian.sha256","@raw"})
        self.assertEqual(native.postlink_inventory_schema(native.POSTLINK_RAW_FILES_V4,"mysync.normal-cgu8-final.v4"),"v4")
        for changed in ({**rows,"../alternate":"a"*64},{k:v for k,v in rows.items() if k!="raw-release.json"},
                        {**{k:v for k,v in rows.items() if k!="../guardian.sha256"},"guardian.sha256":"a"*64}):
            with self.assertRaises(ValueError):native.warm_v4_original_mapping(changed)
        with self.assertRaises(ValueError):
            native.postlink_inventory_schema(native.POSTLINK_RAW_FILES_V3,"mysync.normal-cgu8-final.v4")

class WarmV5CurrentMappingTests(unittest.TestCase):
    def closure_fixture(self):
        deps={"peeroxide_dht":[], "peeroxide":["peeroxide_dht"], "centeral_core":["peeroxide"],
              "hyperbee":["peeroxide"],"hyperdrive_rs":["peeroxide","hyperbee"],"centeral_sdk":[],
              "centeral":["centeral_sdk","centeral_core","hyperdrive_rs"],"mysync":["centeral"],
              "hypercore":[], "unrelated":["hypercore"]}
        rows=[{"target":{"name":n,"kind":["lib"]},"package_id":"path+file:///work/centeral/"+n} for n in deps]
        dirty=native.V5_DIRTY
        closure={"seeds":sorted(native.V5_SEEDS),"dirty":sorted(dirty),
                 "fingerprints":{n:[{"path":"release/build/"+n+"/id/fingerprint/lib-"+n+".json","sha256":"a"*64,"deps":ds[:]}] for n,ds in deps.items()},
                 "edges":{n:sorted(set(deps[n])&dirty) for n in dirty}}
        return closure,rows
    def test_exact_v5_role_inventory_is_distinct_from_v4(self):
        changed=[{"path":"release/mysync","sha256":"a"*64}]+[
            {"path":f"release/build/owned/unit{i}/out/artifact","sha256":"a"*64} for i in range(14)]
        rows={k:"a"*64 for k in native.POSTLINK_V5_RESULTS|{"../guardian.sha256"}|{"target-upper/"+r["path"] for r in changed}}
        out=native.warm_v5_original_mapping(rows,changed)
        with self.assertRaises(ValueError):native.warm_v5_original_mapping(rows,changed[:-1])
        bad=copy.deepcopy(changed);bad[1]["sha256"]="b"*64
        with self.assertRaises(ValueError):native.warm_v5_original_mapping(rows,bad)
        with self.assertRaises(ValueError):native.warm_v5_original_mapping({**rows,"target-upper/release/unexpected":"a"*64},changed)
        self.assertEqual(set(out),native.POSTLINK_V5_RESULTS|{"producer-plan/guardian.sha256","@raw"})
        self.assertEqual(native.postlink_inventory_schema(native.POSTLINK_RAW_FILES_V5,"mysync.normal-cgu8-final.v5"),"v5")
        for f in ("rustc-root-peeroxide_dht.json","mounted-after.log"):
            with self.assertRaises(ValueError):native.warm_v5_original_mapping({k:v for k,v in rows.items() if k!=f},changed)
        with self.assertRaises(ValueError):native.postlink_inventory_schema(native.POSTLINK_RAW_FILES_V4,"mysync.normal-cgu8-final.v5")
        with self.assertRaises(ValueError):native.postlink_inventory_schema(native.POSTLINK_RAW_FILES_V5,"mysync.normal-cgu8-final.v4")
    def test_v5_transitive_actual_dependency_closure_not_root_count(self):
        c,rows=self.closure_fixture()
        self.assertEqual(native.declared_v5_dirty(c,rows),native.V5_DIRTY)
        for mutate in (
            lambda c:c["fingerprints"]["peeroxide"][0]["deps"].clear(),
            lambda c:c["fingerprints"]["unrelated"][0]["deps"].append("peeroxide_dht"),
            lambda c:c["fingerprints"]["peeroxide_dht"][0].update(path="../private"),
            lambda c:c["dirty"].remove("hyperdrive_rs"),
            lambda c:c["edges"]["centeral"].clear(),
            lambda c:c["fingerprints"].pop("hypercore"),
            lambda c:c["seeds"].remove("peeroxide_dht")):
            bad=copy.deepcopy(c);mutate(bad)
            with self.assertRaises(ValueError):native.declared_v5_dirty(bad,rows)
        with self.assertRaises(ValueError):native.declared_v5_dirty(c,rows+[{"target":{"name":"build-script-build","kind":["custom-build"]},"package_id":"path+file:///work/centeral/new"}])

if __name__ == "__main__":
    unittest.main()
