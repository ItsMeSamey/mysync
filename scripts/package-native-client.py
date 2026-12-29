#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Package exact qualified prebuilt libmysync; no compiler, service or install."""
from __future__ import annotations
import argparse
import gzip
import hashlib
import importlib.util
import json
from pathlib import Path, PurePosixPath
import re
import stat
import subprocess

ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("native_policy",ROOT/"scripts/package-native-linux.py")
policy=importlib.util.module_from_spec(spec)
spec.loader.exec_module(policy)
DSO="usr/lib/libmysync.so.1.0.0"
HEADER="usr/include/mysync.h"
PC="usr/lib/pkgconfig/mysync.pc"
NOTICE="usr/share/licenses/libmysync"
INDEX=NOTICE+"/share/dependency-notices.json"
REFERENCE=NOTICE+"/LOCAL-NOTICES.json"
LINKS={"usr/lib/libmysync.so.1":"libmysync.so.1.0.0", "usr/lib/libmysync.so":"libmysync.so.1"}
REQUIRED={DSO,HEADER,PC}


def notice_index(stage:Path,external:Path|None):
    reference=stage/REFERENCE
    if not reference.exists():
        policy.require(external is None,"Unexpected external notice store")
        index=json.loads(policy.physical(stage/INDEX).read_text())
        digests={path.relative_to(stage).as_posix():policy.sha(path) for path in (stage/NOTICE).rglob("*") if path.is_file()}
        verify_index(index,digests)
        return index
    policy.require(external is not None,"Local package external notices require their actual durable record")
    store=policy.directory(external)
    ref=json.loads(policy.physical(reference).read_text())
    policy.exact_keys(ref,{"format","record"},"local notice reference")
    policy.require(ref["format"]=="my-local-notice-reference.v1" and isinstance(ref["record"],str)
                   and re.fullmatch(r"packages/libmysync/[0-9a-f]{64}\.json",ref["record"]) is not None,
                   "Wrong external libmysync notice identity")
    manifest_path=policy.physical(store/ref["record"])
    policy.require(policy.sha(manifest_path)==manifest_path.stem,"External notice manifest digest changed")
    manifest=json.loads(manifest_path.read_text())
    policy.exact_keys(manifest,{"format","package","files"},"external notice manifest")
    policy.require(manifest["format"]=="my-local-notices.v1" and manifest["package"]=="libmysync","Wrong immutable notice package")
    found=None;paths=set();digests={}
    for row in manifest["files"]:
        policy.exact_keys(row,{"path","original_sha256","original_bytes","object","stored_sha256","stored_bytes","compression"},"external notice object")
        path=row["path"]; original=row["original_sha256"]
        policy.require(isinstance(path,str) and path.startswith(NOTICE+"/") and ".." not in PurePosixPath(path).parts and PurePosixPath(path).as_posix()==path and path not in paths
                       and isinstance(original,str) and policy.HEX.fullmatch(original) is not None
                       and row["object"]=="objects/sha256/"+original+".gz" and row["compression"]=="gzip",
                       "External notice object identity invalid")
        paths.add(path);digests[path]=original
        obj=policy.check(store/row["object"],row["stored_sha256"])
        packed=obj.read_bytes();raw=gzip.decompress(packed)
        policy.require(len(packed)==row["stored_bytes"] and len(raw)==row["original_bytes"]
                       and hashlib.sha256(raw).hexdigest()==original,"External notice bytes changed")
        if path==INDEX:found=json.loads(raw)
    policy.require(found is not None,"External dependency notice index absent")
    verify_index(found,digests)
    return found


def verify_index(index,digests):
    policy.require(isinstance(index,list) and bool(index),"Actual client dependency notices absent")
    indexed=set()
    for entry in index:
        policy.require(isinstance(entry,dict) and isinstance(entry.get("files"),list),"Invalid dependency notice entry")
        for row in entry["files"]:
            rel=row["path"];path=NOTICE+"/"+rel
            policy.require(isinstance(rel,str) and rel.startswith("share/dependency-notices/")
                           and PurePosixPath(rel).as_posix()==rel and ".." not in PurePosixPath(rel).parts
                           and path in digests and digests[path]==row["sha256"],
                           "Dependency notice bytes differ from selected index")
            indexed.add(path)
    actual={name for name in digests if name.startswith(NOTICE+"/share/dependency-notices/")}
    policy.require(indexed==actual,"Unindexed dependency notice member")


def validate_stage(stage:Path,proof:dict,external:Path|None):
    stage=policy.directory(stage)
    actual=set()
    for path in stage.rglob("*"):
        rel=path.relative_to(stage).as_posix();mode=path.lstat().st_mode
        if stat.S_ISDIR(mode):
            policy.require(path==path.resolve() and (rel in {"usr","usr/lib","usr/include","usr/lib/pkgconfig","usr/share","usr/share/licenses",NOTICE} or rel.startswith(NOTICE+"/")),"Unexpected client directory")
        elif stat.S_ISLNK(mode):
            policy.require(rel in LINKS and str(path.readlink())==LINKS[rel],"Unexpected client symlink")
            actual.add(rel)
        elif stat.S_ISREG(mode):
            policy.require(rel in REQUIRED or rel.startswith(NOTICE+"/"),"Unexpected client payload file")
            policy.require(not mode&0o111,"Executable file in client-only package")
            actual.add(rel)
        else:raise ValueError("Unexpected client payload object")
    policy.require((REQUIRED|set(LINKS))<=actual,"Incomplete client package")
    policy.verify_provider_client_library(stage/DSO,proof)
    policy.check(stage/HEADER,proof["client_header_sha256"])
    dynamic=subprocess.run(["readelf","-dW",str(stage/DSO)],check=True,capture_output=True,text=True).stdout
    needed=set(re.findall(r"Shared library: \[([^\]]+)\]",dynamic))
    known={"libc.so.6","libm.so.6","libgcc_s.so.1","ld-linux-x86-64.so.2","libdl.so.2","libpthread.so.0","librt.so.1","libutil.so.1"}
    policy.require(bool(needed) and needed<=known,"Actual client DSO needs an unaccounted system library")
    index=notice_index(stage,external)
    policy.require(isinstance(index,list) and bool(index),"Actual client dependency notices absent")
    licenses=policy.runtime_recipe_licenses([{"name":r["name"],"license":r["license_expression"]} for r in index])
    return actual,licenses


def assemble(args):
    receipt=json.loads(policy.check(args.provider_input,args.provider_input_sha256).read_text())
    proof=json.loads(policy.check(args.proof,args.proof_sha256).read_text())
    policy.require(proof.get("format")=="mysync.native-provider-api-proof.v2","Exact qualified client header and export proof required")
    policy.verify_provider_api_proof(proof,receipt)
    policy.require(type(args.pkgrel) is int and 3<=args.pkgrel<=999999,"Client release must advance installed libmysync")
    actual,licenses=validate_stage(args.stage,proof,args.external_notices)
    parent=policy.directory(args.output.parent)
    policy.require(args.output==parent/args.output.name and not args.output.exists() and not args.output.is_symlink(),"Choose new package output")
    args.output.mkdir(mode=0o700)
    marker=args.output/"INCOMPLETE"
    marker.write_text("Client package not completed; do not install.\n")
    # Stream the verified stage directly: no second full DSO/notice copy.
    # Only the two exact checked links are omitted; package() recreates them.
    archive=args.output/"mysync-client-prebuilt.tar.gz"
    policy.make_payload_archive(args.stage,archive,skip_paths=frozenset(LINKS),canonical_modes=True)
    template=policy.physical(ROOT/"packaging/linux/native-client.PKGBUILD.in").read_text()
    replacements={"@PKGREL@":str(args.pkgrel),"@LICENSES@":licenses,
                  "@PROVIDER_DEPENDS@":" ".join("'"+x+"'" for x in policy.provider_capabilities(proof)),
                  "@CLIENT_CAPABILITIES@":" ".join("'"+x+"'" for x in policy.client_capabilities(proof)),
                  "@PAYLOAD_SHA256@":policy.sha(archive)}
    for name,value in replacements.items():
        policy.require(template.count(name)==1,"Invalid client package template");template=template.replace(name,value)
    (args.output/"PKGBUILD").write_text(template)
    (args.output/"qualification.json").write_text(json.dumps({"package":"libmysync","pkgrel":args.pkgrel,
        "provider_input_sha256":args.provider_input_sha256,"proof_sha256":args.proof_sha256,
        "client_sha256":proof["client_sha256"],"client_capabilities":policy.client_capabilities(proof)},sort_keys=True)+"\n")
    marker.unlink()
    print("QUALIFIED_LIBMYSYNC_STAGED (no installation)")


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    for name in ("provider-input","proof","stage","output"):parser.add_argument("--"+name,type=Path,required=True)
    for name in ("provider-input-sha256","proof-sha256"):parser.add_argument("--"+name,required=True)
    parser.add_argument("--pkgrel",type=int,required=True)
    parser.add_argument("--external-notices",type=Path)
    assemble(parser.parse_args())
if __name__=="__main__":main()
