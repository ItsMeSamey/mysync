"""Check the final APKs with Android SDK Build Tools and readelf on PATH."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile
import zipfile


def output(*args):
    return subprocess.check_output(args, text=True)


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def manifest(apk, package, helpers, debug):
    subprocess.run(["zipalign", "-c", "-P", "16", "4", apk], check=True)
    xml = output("aapt2", "dump", "xmltree", "--file", "AndroidManifest.xml", apk)
    nodes = []
    for line in xml.splitlines():
        element = re.search(r"E: (\S+)", line)
        if element:
            nodes.append((element[1], {}))
        attr = re.search(r'A: (?:\S+:)?(\w+)(?:\(0x\w+\))?=("[^"]*"|\S+)', line)
        if attr:
            nodes[-1][1][attr[1]] = attr[2].strip('"')
    require(nodes[0][1]["package"] == package, "Unexpected package ID")
    app, = [a for tag, a in nodes if tag == "application"]
    require((app.get("debuggable") == "true") == debug, "Wrong debug flag")
    require(app.get("allowBackup") == "false", "Backup must be disabled")
    require(app.get("extractNativeLibs") == "true", "Native extraction disabled")
    if not debug:
        require(".syncqa" not in xml, "QA identity in release manifest")
    with zipfile.ZipFile(apk) as z, tempfile.TemporaryDirectory() as d:
        for helper in helpers:
            name = "lib/arm64-v8a/lib" + helper + ".so"
            require(z.namelist().count(name) == 1, "Missing or duplicate " + name)
            exe = Path(d) / "helper"
            exe.write_bytes(z.read(name))
            elf = output("readelf", "-hlW", exe)
            require("AArch64" in elf and "interpreter: /system/bin/linker64" in elf,
                    "Unexpected executable format")
            loads = [int(s.split()[-1], 16) for s in elf.splitlines() if s.strip().startswith("LOAD ")]
            require(loads and min(loads) >= 16384, "16 KiB alignment required")
    return nodes


def signer(apk):
    text = output("apksigner", "verify", "--print-certs", apk)
    digests = re.findall(r"certificate SHA-256 digest: ([\da-f]{64})", text)
    require(len(digests) == 1, "Expected one verified signing identity")
    return digests[0]


def main():
    p = argparse.ArgumentParser()
    p.add_argument("centeral")
    p.add_argument("mypass")
    mode = p.add_mutually_exclusive_group()
    mode.add_argument("--debug", action="store_true")
    mode.add_argument("--unsigned-candidate", action="store_true")
    args = p.parse_args()
    suffix = ".syncqa" if args.debug else ""
    account = "com.smallthingz.centeral" + suffix
    client = "dev.mypass" + suffix
    permission = account + ".permission.SYNC"
    server = manifest(args.centeral, account, ["centeral-account", "centeral-passwords",
                      "centeral-provider", "centeral-folders"], args.debug)
    vault = manifest(args.mypass, client, ["mypass"], args.debug)
    require(any(t == "permission" and a.get("name") == permission and
                int(a["protectionLevel"], 0) == 2 for t, a in server), "Signature permission required")
    providers = [a for t, a in server if t == "provider" and a.get("exported") == "true"]
    require(len(providers) == 2, "Unexpected exported providers")
    folder_permission = account + ".permission.FOLDERS"
    require(any(t == "permission" and a.get("name") == folder_permission and
                int(a["protectionLevel"], 0) == 2 for t, a in server), "Missing folder signature permission")
    require(any(a.get("authorities") == account + ".folders" and
                a.get("permission") == folder_permission for a in providers), "Incorrect folder provider")
    provider, = [a for a in providers if a.get("authorities") == account + ".passwords"]
    require(provider.get("permission") == permission and provider.get("authorities") ==
            account + ".passwords", "Incorrect password provider")
    for nodes, peer in [(server, client), (vault, account)]:
        require(any(t == "package" and a.get("name") == peer for t, a in nodes), "Missing peer visibility")
    permissions = {a["name"] for t, a in vault if t == "uses-permission"}
    require(permission in permissions and "android.permission.INTERNET" not in permissions,
            "MyPass must sync through Centeral")
    if args.unsigned_candidate:
        print("PASS candidate packaging only. Signatures unverified.")
    else:
        require(signer(args.centeral) == signer(args.mypass), "Signing identity mismatch")
        print("PASS packaging and matching signatures")


if __name__ == "__main__":
    main()
