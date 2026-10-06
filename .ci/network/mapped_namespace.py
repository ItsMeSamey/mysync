#!/usr/bin/env python3
"""Map only observed task owners into an owned, pipe-gated user namespace."""
import argparse
import json
import os
from pathlib import Path
import select
import shutil
import signal
import stat
import subprocess
import sys
import time

PRIVATE_FLAGS = ["--mount", "--net", "--pid", "--fork", "--mount-proc", "--propagation", "private", "--kill-child"]
REQUIRED_CAPS = (1 << 1) | (1 << 6) | (1 << 7) | (1 << 21) | (1 << 31)
IDENTITY_SOURCE = r'''
def identity():
    status = {}
    for line in Path("/proc/self/status").read_text().splitlines():
        key, _, value = line.partition(":")
        if key in {"Uid", "Gid", "Groups", "CapEff", "CapBnd", "NoNewPrivs", "Seccomp"}:
            status[key] = value.strip()
    try:
        profile = Path("/proc/self/attr/current").read_text().strip()
    except OSError as error:
        profile = type(error).__name__ + ": " + str(error)
    return {"pid": os.getpid(), "uid": os.getuid(), "gid": os.getgid(), "status": status,
            "uid_map": Path("/proc/self/uid_map").read_text(), "gid_map": Path("/proc/self/gid_map").read_text(),
            "lsm_profile": profile,
            "namespaces": {name: os.readlink("/proc/self/ns/" + name) for name in ("user", "mnt", "net", "pid")}}

def access_probe(paths):
    rows = []
    for name, value in paths.items():
        row = {"name": name, "path": value}
        try:
            info = os.stat(value)
            row.update(uid=info.st_uid, gid=info.st_gid, mode=oct(info.st_mode & 0o7777))
            if stat.S_ISDIR(info.st_mode):
                row["searchable"] = os.access(value, os.X_OK, effective_ids=True)
                row["writable"] = os.access(value, os.W_OK, effective_ids=True)
                row["ok"] = row["searchable"] and (row["writable"] if name in {"output", "candidate"} else True)
            else:
                with open(value, "rb") as stream:
                    row["read_bytes"] = len(stream.read(1))
                row["executable"] = os.access(value, os.X_OK, effective_ids=True)
                row["ok"] = row["read_bytes"] == 1 and (row["executable"] if name in {"worker", "node"} else True)
        except OSError as error:
            row.update(ok=False, errno=error.errno, error=type(error).__name__ + ": " + str(error))
        rows.append(row)
    return {"identity": identity(), "access": rows}
'''
exec(IDENTITY_SOURCE)

FINAL_SOURCE = "import json, os, stat, sys\nfrom pathlib import Path\n" + IDENTITY_SOURCE + r'''
control, report = int(sys.argv[1]), int(sys.argv[2])
payload = json.loads(sys.argv[3])
observation = access_probe(payload["paths"])
os.write(report, (json.dumps({"stage": "private-ready", "observation": observation}) + "\n").encode())
if os.read(control, 16) != b"execute\n":
    raise SystemExit(125)
os.close(control)
os.close(report)
os.execvpe(payload["command"][0], payload["command"], os.environ)
'''
USER_SOURCE = "import json, os, sys\nfrom pathlib import Path\n" + IDENTITY_SOURCE + r'''
control, report = int(sys.argv[1]), int(sys.argv[2])
payload = json.loads(sys.argv[3])
os.setgroups([])
os.unshare(os.CLONE_NEWUSER)
os.write(report, (json.dumps({"stage": "user-created", "identity": identity()}) + "\n").encode())
if os.read(control, 16) != b"mapped\n":
    raise SystemExit(125)
os.execvpe("unshare", ["unshare"] + payload["flags"] + [sys.executable, "-c", payload["final_source"], str(control), str(report), json.dumps(payload)], os.environ)
'''

def map_rows(text):
    rows = [list(map(int, line.split())) for line in text.splitlines() if line.strip()]
    if any(len(row) != 3 or row[2] != 1 for row in rows):
        raise RuntimeError("only explicit single-ID mappings are permitted")
    return sorted(rows)

def derive_maps(runner_uid, runner_gid, ancestry):
    if type(runner_uid) is not int or type(runner_gid) is not int or not (0 < runner_uid < 2 ** 31 and 0 < runner_gid < 2 ** 31):
        raise RuntimeError("actual non-root hosted runner identity required")
    if any(row["uid"] not in {0, runner_uid} for row in ancestry):
        raise RuntimeError("task path has an unreviewed owner; do not broaden UID mappings")
    groups = {0, runner_gid} | {row["gid"] for row in ancestry}
    if len(groups) > 4 or any(type(value) is not int or not 0 <= value < 2 ** 31 for value in groups):
        raise RuntimeError("observed task ancestor group mapping exceeds its bounded contract")
    return {"uid": [[value, value, 1] for value in sorted({0, runner_uid})],
            "gid": [[value, value, 1] for value in sorted(groups)]}

def read_message(fd, timeout):
    deadline = time.monotonic() + timeout
    data = bytearray()
    while b"\n" not in data:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([fd], [], [], left)[0]:
            raise RuntimeError("owned namespace handshake timed out")
        chunk = os.read(fd, 4096)
        if not chunk or len(data) + len(chunk) > 65536:
            raise RuntimeError("closed or oversized owned namespace handshake")
        data.extend(chunk)
    if not data.endswith(b"\n") or data.count(b"\n") != 1:
        raise RuntimeError("malformed owned namespace handshake")
    return json.loads(data)

def validate_private(observation, host, expected):
    child = observation["identity"]
    if child["pid"] != 1 or child["uid"] != 0 or child["gid"] != 0:
        raise RuntimeError("private namespace init must be mapped root")
    if any(child["status"].get(key, "").split() != ["0"] * 4 for key in ("Uid", "Gid")) or child["status"].get("Groups") != "":
        raise RuntimeError("private real/effective/saved/filesystem IDs or cleared groups differ")
    if any(child["namespaces"][name] == host["namespaces"][name] for name in ("user", "mnt", "net", "pid")):
        raise RuntimeError("user/mount/network/PID namespace isolation missing")
    if child["status"].get("NoNewPrivs") != "1" or map_rows(child["uid_map"]) != expected["uid"] or map_rows(child["gid_map"]) != expected["gid"]:
        raise RuntimeError("private namespace map or NoNewPrivileges readback differs")
    if not observation["access"] or not all(row.get("ok") is True for row in observation["access"]):
        raise RuntimeError("mapped namespace still cannot access its exact task inputs/outputs")

def stop_owned_child(process, pidfd, record):
    """The caller closes gates first; a missing pidfd can only precede mapping."""
    if process.poll() is not None:
        return True
    try:
        if pidfd is None:
            if record.get("execution_admitted") or record.get("child_before_mapping"):
                raise RuntimeError("missing pidfd after mapping admission")
            record["cleanup_before_pidfd"] = True
            try:
                record["cleanup_child_exit_code"] = process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                # This exact unreaped Popen child is still gated before map/exec.
                process.kill()
                record["cleanup_child_exit_code"] = process.wait(timeout=5)
        else:
            signal.pidfd_send_signal(pidfd, signal.SIGKILL)
            record["cleanup_child_exit_code"] = process.wait(timeout=10)
        return True
    except Exception as error:
        record["cleanup_error"] = type(error).__name__ + ": " + str(error)
        return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--receipt", required=True)
    parser.add_argument("--diagnose-original", action="store_true")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        parser.error("command required after --")
    workspace = Path(os.environ["GITHUB_WORKSPACE"]).resolve()
    candidate = workspace / "candidate"
    receipt = Path(args.receipt).resolve()
    receipt.relative_to(candidate / "build/network")
    if receipt.exists() or os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_OS") != "Linux":
        raise RuntimeError("fresh receipt on hosted Linux required")
    record = {"status": "failed", "started_unix": time.time(), "command": command}
    process = None
    pidfd = None
    fds = []
    code = 125
    try:
        if not all(hasattr(os, name) for name in ("unshare", "CLONE_NEWUSER", "pidfd_open")) or not hasattr(signal, "pidfd_send_signal"):
            raise RuntimeError("kernel-backed user namespace and pidfd APIs required; no fallback")
        host = identity()
        record["host_identity"] = host
        if host["uid"] != 0 or host["gid"] != 0 or host["status"].get("NoNewPrivs") != "1":
            raise RuntimeError("owned root unit with NoNewPrivileges is required")
        runner_uid = int(os.environ["CENTERAL_NETWORK_RUNNER_UID"])
        runner_gid = int(os.environ["CENTERAL_NETWORK_RUNNER_GID"])
        node = shutil.which("node")
        if not node:
            raise RuntimeError("pinned Node path unavailable")
        paths = {"helper": str(Path(__file__).with_name("namespace_preflight.py").resolve()),
                 "namespace_script": str(candidate / "centeral/scripts/qualify-network.sh"),
                 "worker": str(candidate / "build/network/worker"), "node": str(Path(node).resolve()),
                 "candidate": str(candidate), "output": str(receipt.parent)}
        ancestry = {}
        for value in paths.values():
            path = Path(value)
            for item in (path, *path.parents):
                info = item.stat()
                ancestry[str(item)] = {"path": str(item), "uid": info.st_uid, "gid": info.st_gid, "mode": oct(stat.S_IMODE(info.st_mode))}
        record["ancestry"] = list(ancestry.values())
        record["runner_identity"] = {"uid": runner_uid, "gid": runner_gid}
        if args.diagnose_original:
            probe = "import json, os, stat, sys\nfrom pathlib import Path\n" + IDENTITY_SOURCE + "\nprint(json.dumps(access_probe(json.loads(sys.argv[1]))))\n"
            observed = subprocess.run(["unshare", "--user", "--map-root-user", *PRIVATE_FLAGS, sys.executable, "-", json.dumps(paths)], input=probe, capture_output=True, text=True, timeout=15)
            record["original_map_probe"] = {"exit_code": observed.returncode, "stdout": observed.stdout, "stderr": observed.stderr}
            if observed.returncode != 0:
                raise RuntimeError("read-only original-map diagnostic did not complete")
            record["original_map_probe"]["observation"] = json.loads(observed.stdout)
        if int(host["status"]["CapEff"], 16) & REQUIRED_CAPS != REQUIRED_CAPS:
            raise RuntimeError("retained owned-child mapping capabilities are required")
        if candidate.stat().st_uid != runner_uid or Path(__file__).stat().st_uid != runner_uid:
            raise RuntimeError("recorded runner does not own both checked-out task inputs")
        expected = derive_maps(runner_uid, runner_gid, record["ancestry"])
        record["requested_maps"] = expected
        control_r, control_w = os.pipe()
        report_r, report_w = os.pipe()
        fds = [control_r, control_w, report_r, report_w]
        payload = {"paths": paths, "command": command, "flags": PRIVATE_FLAGS, "final_source": FINAL_SOURCE}
        process = subprocess.Popen([sys.executable, "-c", USER_SOURCE, str(control_r), str(report_w), json.dumps(payload)], pass_fds=(control_r, report_w))
        pidfd = os.pidfd_open(process.pid)
        for fd in (control_r, report_w):
            os.close(fd)
            fds.remove(fd)
        ready = read_message(report_r, 10)
        if ready.get("stage") != "user-created" or ready["identity"]["pid"] != process.pid:
            raise RuntimeError("unexpected owned child readiness")
        if ready["identity"]["namespaces"]["user"] == host["namespaces"]["user"] or ready["identity"]["uid_map"].strip() or ready["identity"]["gid_map"].strip():
            raise RuntimeError("owned child must have a fresh unmapped user namespace")
        child = Path("/proc") / str(process.pid)
        if os.readlink(child / "ns/user") != ready["identity"]["namespaces"]["user"]:
            raise RuntimeError("owned child namespace identity changed")
        record["child_before_mapping"] = ready["identity"]
        (child / "setgroups").write_text("deny\n")
        for key in ("uid", "gid"):
            (child / (key + "_map")).write_text("".join(" ".join(map(str, row)) + "\n" for row in expected[key]))
            if map_rows((child / (key + "_map")).read_text()) != expected[key]:
                raise RuntimeError("parent observed unexpected child mapping")
        os.write(control_w, b"mapped\n")
        ready = read_message(report_r, 10)
        if ready.get("stage") != "private-ready":
            raise RuntimeError("unexpected private namespace readiness")
        record["mapped_private_probe"] = ready["observation"]
        validate_private(ready["observation"], host, expected)
        record["execution_admitted"] = True
        os.write(control_w, b"execute\n")
        code = process.wait()
        record["child_exit_code"] = code
        record["status"] = "success" if code == 0 else "failed"
    except Exception as error:
        record["error"] = type(error).__name__ + ": " + str(error)
    finally:
        for fd in fds:
            os.close(fd)
        if process is not None and not stop_owned_child(process, pidfd, record):
            code = 125
        if process is not None:
            record["observed_child_exit_code"] = process.returncode
        if pidfd is not None:
            os.close(pidfd)
        record["exit_code"] = code
        record["finished_unix"] = time.time()
        with receipt.open("x") as stream:
            stream.write(json.dumps(record, indent=2) + "\n")
    return code if 0 <= code <= 255 else 125

if __name__ == "__main__":
    raise SystemExit(main())
