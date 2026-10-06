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

def forwarding_value(observation, expected_namespace):
    if set(observation) != {"proc", "private_proc"}:
        raise RuntimeError("both proc views must report forwarding")
    values = []
    for row in observation.values():
        if row.get("namespace") != expected_namespace:
            raise RuntimeError("forwarding observation came from an unexpected network namespace")
        value = row.get("value")
        if type(value) is not int or value not in (0, 1):
            raise RuntimeError("forwarding must be exactly 0 or 1")
        values.append(value)
    if values[0] != values[1]:
        raise RuntimeError("proc views disagree about network forwarding")
    return values[0]

def validate_forwarding_pair(observations, outer_namespace, router_namespace, outer_expected, router_expected):
    if outer_namespace == router_namespace:
        raise RuntimeError("router must have a distinct network namespace")
    if any(type(value) is not int or value not in (0, 1) for value in (outer_expected, router_expected)):
        raise RuntimeError("expected forwarding values must be exactly 0 or 1")
    if forwarding_value(observations["outer"], outer_namespace) != outer_expected:
        raise RuntimeError("outer private forwarding changed from its recorded baseline")
    if forwarding_value(observations["router"], router_namespace) != router_expected:
        raise RuntimeError("private router forwarding did not match the requested value")

def read_forwarding(prefix, private_proc):
    observation = {}
    for name, proc in (("proc", Path("/proc")), ("private_proc", private_proc)):
        namespace = run(*prefix, "readlink", str(proc / "self/ns/net")).strip()
        raw = run(*prefix, "cat", str(proc / "sys/net/ipv4/ip_forward")).strip()
        if raw not in ("0", "1"):
            raise RuntimeError("forwarding readback must be exactly 0 or 1")
        observation[name] = {"namespace": namespace, "value": int(raw)}
    return observation

def qualify_forwarding(private_proc, prefix, outer_namespace, router_namespace, record):
    check = {"status": "failed", "outer_namespace": outer_namespace, "router_namespace": router_namespace}
    record["forwarding_check"] = check
    def observe():
        return {"outer": read_forwarding((), private_proc), "router": read_forwarding(prefix, private_proc)}
    check["initial"] = observe()
    outer_before = forwarding_value(check["initial"]["outer"], outer_namespace)
    router_before = forwarding_value(check["initial"]["router"], router_namespace)
    validate_forwarding_pair(check["initial"], outer_namespace, router_namespace, outer_before, router_before)
    opposite = 1 - outer_before
    check["opposite_to_outer_baseline"] = opposite
    for label, requested in (("after_opposite", opposite), ("after_enable", 1)):
        run(*prefix, "sh", "-c", 'printf "%s" "$1" > "$2"', "private-forwarding",
            str(requested), str(private_proc / "sys/net/ipv4/ip_forward"))
        check[label] = observe()
        validate_forwarding_pair(check[label], outer_namespace, router_namespace, outer_before, requested)
    check["status"] = "success"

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
        router_namespace = "net:[" + str(Path("/run/netns/qa-router").stat().st_ino) + "]"
        qualify_forwarding(private_proc, prefix, record["namespaces"]["net"], router_namespace, record)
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
