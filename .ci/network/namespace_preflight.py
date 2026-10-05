#!/usr/bin/env python3
"""Tooling readiness only; all mutations require verified private namespaces."""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys

def run(*argv, input=None):
    result = subprocess.run(argv, input=input, text=True, capture_output=True, timeout=10)
    steps.append({"argv": list(argv), "exit_code": result.returncode,
                  "stdout": result.stdout, "stderr": result.stderr})
    if result.returncode:
        raise RuntimeError("private capability failed: " + str(argv) + ": " + result.stderr)
    return result.stdout

if __name__ == "__main__":
    output = Path(sys.argv[1])
    host = json.loads(sys.argv[2])
    steps = []
    record = {"status": "failed", "steps": steps, "application_processes": 0}
    try:
        if (os.readlink("/proc/self/ns/net") == host["netns"]
                or os.readlink("/proc/self/ns/mnt") == host["mountns"] or os.getpid() != 1):
            raise RuntimeError("new private net/mount/PID namespaces required")
        mountinfo = Path("/proc/self/mountinfo").read_text()
        if any("shared:" in line.split(" - ")[0] for line in mountinfo.splitlines()):
            raise RuntimeError("mount propagation must be private")
        record["namespaces"] = {name: os.readlink("/proc/self/ns/" + name) for name in ("user", "net", "mnt", "pid")}
        run("mount", "-t", "tmpfs", "tmpfs", "/run")
        Path("/run/netns").mkdir()
        private_proc = output / "private-proc"
        private_proc.mkdir()
        run("mount", "-t", "proc", "proc", str(private_proc))
        run("ip", "link", "set", "lo", "up")
        run("ip", "netns", "add", "qa-router")
        run("ip", "link", "add", "qa-left", "type", "veth", "peer", "name", "qa-right")
        run("ip", "link", "set", "qa-right", "netns", "qa-router")
        prefix = ("nsenter", "--net=/run/netns/qa-router", "--")
        run(*prefix, "ip", "link", "set", "lo", "up")
        run(*prefix, "sh", "-c", "printf 1 > " + str(private_proc / "sys/net/ipv4/ip_forward"))
        if run(*prefix, "cat", str(private_proc / "sys/net/ipv4/ip_forward")).strip() != "1":
            raise RuntimeError("private router forwarding unavailable")
        if Path("/proc/sys/net/ipv4/ip_forward").read_text().strip() != "0":
            raise RuntimeError("router sysctl escaped its nested namespace")
        rules = "table ip qa_capability {\n chain nat { type nat hook postrouting priority srcnat; policy accept; ip saddr 198.18.60.0/24 counter masquerade; }\n}\n"
        run(*prefix, "nft", "-f", "-", input=rules)
        run(*prefix, "nft", "-j", "list", "table", "ip", "qa_capability")
        if "qa_capability" in run("nft", "list", "tables"):
            raise RuntimeError("router firewall escaped its nested namespace")
        with socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3)):
            record["AF_PACKET"] = True
        if run("ip", "route", "show", "default").strip():
            raise RuntimeError("private WAN must have no external default route")
        record["status"] = "success"
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
    (output / "capabilities.json").write_text(json.dumps(record, indent=2) + "\n")
    print(json.dumps({"status": record["status"], "error": record.get("error")}), flush=True)
    raise SystemExit(0 if record["status"] == "success" else 125)
