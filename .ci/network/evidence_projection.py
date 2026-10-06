"""Pure projections of pinned private-network log schemas, never a redactor."""
import hashlib
import ipaddress
import json
import re

MAX_INPUT_BYTES = 64 * 1024 * 1024
MAX_LINE_BYTES = 256 * 1024
MAX_LINES = 250000
MAX_RECORDS = 50000
MAX_OUTPUT_BYTES = 32 * 1024 * 1024
MAX_ITEMS = 1024
TEST = "net::qualification_worker::namespace_peer"
CASES = frozenset({
    "cross-network-account-connection", "file-replication-integrity", "tcp-tunnel-2MiB",
    "simultaneous-8MiB-tcp-tunnels", "active-duplex-udp-outage", "suspend-offline-writes-resume",
    "six-recovery-cycles-resource-bounds", "one-provider-restart-and-replay",
    "short-udp-outage-recovery", "extended-udp-outage-recovery",
    "automatic-local-address-handover", "both-providers-restart-and-replay",
    "relay-to-direct-upgrade",
})
ROW_CASES = CASES | {"infrastructure"} | {
    "worker-completion-" + name for name in ("a", "b", "bootstrap1", "bootstrap2", "bootstrap3", "bootstrap4")
}
EXECUTABLES = frozenset({
    "node", "nodejs", "python", "python3", "bash", "sh", "dash", "cargo", "rustc",
    "cc", "gcc", "clang", "ld", "lld", "git", "npm", "npx", "bun", "bunx",
    "java", "javaw", "adb", "qemu-system-x86_64", "qemu-system-aarch64",
    "Runner.Worker", "Runner.Listener", "systemd", "containerd", "dockerd",
})
HEX = re.compile(r"[0-9a-f]{64}\Z")
SUMMARY = re.compile(
    r"test result: (ok|FAILED)\. ([01]) passed; ([01]) failed; 0 ignored; 0 measured; "
    r"([0-9]{1,9}) filtered out; finished in ([0-9]{1,10}\.[0-9]{2})s\Z"
)
BUSY = re.compile(r"BUSY pid=([1-9][0-9]{0,9}) cpu=(new-running|[0-9]{1,9}\.[0-9]% core) cmd=(.*)\Z")


def _sha(raw):
    return hashlib.sha256(raw).hexdigest()


def _dump(value):
    return (json.dumps(value, sort_keys=True, ensure_ascii=True, separators=(",", ":")) + "\n").encode()


def _keys(value, keys):
    return isinstance(value, dict) and set(value) == set(keys.split())


def _uint(value, maximum=(1 << 64) - 1):
    return type(value) is int and 0 <= value <= maximum


def _bool(value):
    return type(value) is bool


def _key(value):
    return isinstance(value, str) and HEX.fullmatch(value) is not None


def _list(value, check):
    return isinstance(value, list) and len(value) <= MAX_ITEMS and all(check(item) for item in value)


def _remote(value):
    if value is None:
        return True
    if not isinstance(value, str) or len(value) > 96:
        return False
    try:
        host, port = value.rsplit(":", 1)
        if host.startswith("[") and host.endswith("]"):
            host = host[1:-1]
        # A zone identifier is not produced by this fixture and could carry text.
        if "%" in host or not re.fullmatch(r"[0-9]{1,5}", port):
            return False
        ipaddress.ip_address(host)
        return int(port) <= 65535
    except ValueError:
        return False


def _connection(value):
    return (_keys(value, "key generation closing queued") and _key(value["key"])
            and _uint(value["generation"]) and _bool(value["closing"]) and _uint(value["queued"]))


def _route(value):
    return (_keys(value, "key connected remote") and _key(value["key"])
            and _bool(value["connected"]) and _remote(value["remote"]))


def _peer(value):
    return (_keys(value, "key attempts priority queued connecting client proven explicit waiting force_relaying")
            and _key(value["key"]) and _uint(value["attempts"])
            and value["priority"] in ("VeryLow", "Low", "Normal", "High", "VeryHigh")
            and all(_bool(value[key]) for key in
                    ("queued", "connecting", "client", "proven", "explicit", "waiting", "force_relaying")))


def _status(value):
    return (_keys(value, "peers connections routes tracked peer_details forced tasks fds")
            and _list(value["peers"], _key) and _list(value["connections"], _connection)
            and _list(value["routes"], _route) and _list(value["peer_details"], _peer)
            and all(_uint(value[key]) for key in ("tracked", "forced", "tasks"))
            and (value["fds"] is None or _uint(value["fds"])))


def _no_duplicates(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError("duplicate JSON key")
        value[key] = item
    return value


def _bad_constant(_):
    raise ValueError("nonfinite JSON constant")


def _json(text):
    return json.loads(text, object_pairs_hook=_no_duplicates, parse_constant=_bad_constant)


def _worker(line):
    prefix = "test " + TEST + " ... "
    if line.startswith(prefix) and line[len(prefix):].startswith("QA "):
        line = line[len(prefix):]
    if line.startswith("QA "):
        try:
            value = _json(line[3:])
        except (ValueError, RecursionError):
            return None, "malformed_known"
        if _keys(value, "ready key tcp_port udp_port dht_port") and value["ready"] is True:
            if _key(value["key"]) and all(_uint(value[key], 65535) for key in ("tcp_port", "udp_port", "dht_port")):
                return {"kind": "qa_ready", "value": value}, None
        elif _keys(value, "complete") and value["complete"] is True:
            return {"kind": "qa_complete", "value": {"complete": True}}, None
        elif _keys(value, "ok") and _status(value["ok"]):
            return {"kind": "qa_status", "value": value["ok"]}, None
        return None, "unapproved_qa"
    if line == "running 1 test":
        return {"kind": "rust_marker", "marker": line}, None
    if line in ("ok", "FAILED", prefix + "ok", prefix + "FAILED"):
        return {"kind": "rust_marker", "marker": line}, None
    match = SUMMARY.fullmatch(line)
    if match and ((match[1], match[2], match[3]) in (("ok", "1", "0"), ("FAILED", "0", "1"))):
        return {"kind": "rust_one_test_result", "marker": line,
                "passed": match[1] == "ok", "filtered_out": int(match[4]),
                "duration_seconds": match[5]}, None
    return None, "unrecognized"


def _row(value):
    if (not isinstance(value, dict) or not isinstance(value.get("case"), str)
            or value["case"] not in ROW_CASES or not _bool(value.get("passed"))):
        return None
    keys = set(value)
    if keys == {"case", "passed"} and value["case"] in CASES and value["passed"]:
        return {"case": value["case"], "passed": True, "error_present": False}
    if keys == {"case", "passed", "error"} and not value["passed"] and isinstance(value["error"], str):
        return {"case": value["case"], "passed": False, "error_present": True,
                "error_omitted": True, "error_sha256": _sha(value["error"].encode())}
    if (keys == {"case", "passed", "exit_code"} and value["case"].startswith("worker-completion-")
            and not value["passed"] and (value["exit_code"] is None or
                type(value["exit_code"]) is int and -(1 << 31) <= value["exit_code"] < (1 << 31))):
        return {"case": value["case"], "passed": False, "exit_code": value["exit_code"], "error_present": False}
    return None


def _executable(command):
    first = command.split(None, 1)[0] if command.split(None, 1) else ""
    name = first.rsplit("/", 1)[-1]
    if name in EXECUTABLES:
        return name
    if re.fullmatch(r"python3\.[0-9]{1,2}", name):
        return "python3"
    return "unrecognized"


def _identity(value, expected_pid=None):
    return (_keys(value, "pid ppid start_ticks")
            and _uint(value["pid"], (1 << 31) - 1) and value["pid"] > 0
            and (expected_pid is None or value["pid"] == expected_pid)
            and _uint(value["ppid"], (1 << 31) - 1) and _uint(value["start_ticks"]))


def _identity_snapshot(value, pid):
    if (not _keys(value, "identity ignored_tree_member ancestry ancestry_stop ignored_roots ignored_roots_omitted")
            or not (value["identity"] is None or _identity(value["identity"], pid))
            or not _bool(value["ignored_tree_member"])
            or value["ancestry_stop"] not in ("root", "missing", "cycle", "limit")
            or not isinstance(value["ancestry"], list) or len(value["ancestry"]) > 32
            or not all(_identity(item) for item in value["ancestry"])
            or not isinstance(value["ignored_roots"], list) or len(value["ignored_roots"]) > 8
            or not _uint(value["ignored_roots_omitted"], (1 << 32) - 1)):
        return False
    ancestry = value["ancestry"]
    if (value["identity"] is None) != (not ancestry):
        return False
    if ancestry:
        if ancestry[0] != value["identity"] or len({item["pid"] for item in ancestry}) != len(ancestry):
            return False
        if any(parent["ppid"] != child["pid"] for parent, child in zip(ancestry, ancestry[1:])):
            return False
    root_pids = set()
    for root in value["ignored_roots"]:
        if (not _keys(root, "pid identity") or not _uint(root["pid"], (1 << 31) - 1)
                or root["pid"] == 0
                or not (root["identity"] is None or _identity(root["identity"], root["pid"]))):
            return False
        if root["pid"] in root_pids:
            return False
        root_pids.add(root["pid"])
    return True


def _busy_identity(value):
    """Validate numeric observations, without deriving process attribution.

    Consumers may consider an identity beside a preceding BUSY observation with
    the same PID, but must also bind its recorded birth identity and ordering.
    Standalone, missing, changed or unavailable identity never establishes
    ownership, attribution or a qualification pass.
    """
    if (not _keys(value, "schema pid monitor_pid monitor_ancestor_member before after live")
            or value["schema"] != "host-quiet-busy-identity-v1"
            or not _uint(value["pid"], (1 << 31) - 1) or value["pid"] == 0
            or not _uint(value["monitor_pid"], (1 << 31) - 1) or value["monitor_pid"] == 0
            or not _bool(value["monitor_ancestor_member"])
            or not _identity_snapshot(value["before"], value["pid"])
            or not _identity_snapshot(value["after"], value["pid"])):
        return False
    live = value["live"]
    if (not _keys(live, "status identity cgroup_matches_monitor")
            or live["status"] not in ("stable", "changed", "unavailable")
            or not (live["identity"] is None or _identity(live["identity"], value["pid"]))):
        return False
    if live["status"] == "stable":
        return (live["identity"] is not None and live["identity"] == value["after"]["identity"]
                and _bool(live["cgroup_matches_monitor"]))
    return live["cgroup_matches_monitor"] is None


def _matrix(line):
    if line.startswith("BUSY_IDENTITY "):
        try:
            value = _json(line[len("BUSY_IDENTITY "):])
        except (ValueError, RecursionError):
            return None, "malformed_known"
        if _busy_identity(value):
            return {"kind": "guard_identity", "value": value}, None
        return None, "malformed_known"
    if line in ("CONTAMINATED", "HOLD", "QUIET"):
        return {"kind": "guard_marker", "marker": line}, None
    busy = BUSY.fullmatch(line)
    if busy and int(busy[1]) < (1 << 31) and 0 < len(busy[3]) <= 240:
        return {"kind": "guard_busy", "pid": int(busy[1]), "cpu": busy[2],
                "executable": _executable(busy[3]), "logged_command_sha256": _sha(busy[3].encode()),
                "command_scope": "entire_logged_tail_source_truncates_to_240_characters"}, None
    for marker in ("PASS", "FAIL"):
        prefix = marker + " "
        if line.startswith(prefix):
            case, separator, tail = line[len(prefix):].partition(" ")
            if case in CASES and ((marker == "PASS" and not separator) or marker == "FAIL"):
                return {"kind": "case_marker", "marker": marker, "case": case,
                        "error_omitted": marker == "FAIL"}, None
            return None, "malformed_known"
    if line.startswith("MATRIX_COMPLETE "):
        try:
            _, mode, body = line.split(" ", 2)
            values = _json(body)
            if mode not in ("routed", "cone", "nat", "relay") or not isinstance(values, list) or len(values) > 32:
                return None, "malformed_known"
            rows = [_row(value) for value in values]
            if any(row is None for row in rows):
                return None, "malformed_known"
            return {"kind": "matrix_complete", "mode": mode, "rows": rows}, None
        except (ValueError, RecursionError, TypeError, UnicodeError):
            return None, "malformed_known"
    if line.startswith("BUSY "):
        return None, "malformed_known"
    return None, "unrecognized"


def _project(raw, kind, parser):
    if not isinstance(raw, bytes):
        raise TypeError("projection requires bytes")
    if len(raw) > MAX_INPUT_BYTES:
        raise ValueError("projection input exceeds byte bound")
    records = []
    omissions = {}
    kinds = {}
    count = 0
    size = 0
    # Splitting only LF matches producer framing; retain each original LF/CRLF in its line hash.
    position = 0
    while position < len(raw):
        end = raw.find(b"\n", position)
        end = len(raw) if end < 0 else end + 1
        original = raw[position:end]
        position = end
        count += 1
        if count > MAX_LINES:
            raise ValueError("projection input exceeds line bound")
        if len(original) > MAX_LINE_BYTES:
            record, reason = None, "oversized_line"
        else:
            try:
                line = original.removesuffix(b"\n").removesuffix(b"\r").decode("utf-8", errors="strict")
                record, reason = parser(line)
            except UnicodeDecodeError:
                record, reason = None, "invalid_utf8"
        if record is None:
            omissions[reason] = omissions.get(reason, 0) + 1
            continue
        record["source_line"] = count
        record["source_line_sha256"] = _sha(original)
        encoded = _dump(record)
        size += len(encoded)
        if len(records) >= MAX_RECORDS or size > MAX_OUTPUT_BYTES // 2:
            raise ValueError("projection records exceed output bound")
        records.append(record)
        kinds[record["kind"]] = kinds.get(record["kind"], 0) + 1
    metadata = {
        "schema": "centeral-private-log-projection-v1", "kind": kind,
        "source_sha256": _sha(raw), "source_bytes": len(raw), "source_lines": count,
        "retained_records": len(records), "omitted_lines": sum(omissions.values()),
        "omitted_by_reason": omissions, "record_counts": kinds,
        "qualification_success_inferred": False,
    }
    if kind == "private_worker":
        metadata["completion_markers"] = {
            "qa_complete": kinds.get("qa_complete", 0),
            "rust_one_test_passed": sum(r["kind"] == "rust_one_test_result" and r["passed"] for r in records),
            "rust_one_test_failed": sum(r["kind"] == "rust_one_test_result" and not r["passed"] for r in records),
        }
    projected = _dump({"metadata": metadata, "records": records})
    if len(projected) > MAX_OUTPUT_BYTES:
        raise ValueError("projection exceeds output byte bound")
    return projected, dict(metadata, projected_sha256=_sha(projected), projected_bytes=len(projected))


def project_private_worker(raw):
    """Return (versioned JSON bytes, metadata) with approved worker evidence only."""
    return _project(raw, "private_worker", _worker)


def project_matrix_guard(raw):
    """Return (versioned JSON bytes, metadata) with typed guard and case markers only."""
    return _project(raw, "matrix_guard", _matrix)


def project_matrix_results(raw):
    """Project the fixed results-array schema; invalid JSON/root/bounds fail closed."""
    if not isinstance(raw, bytes):
        raise TypeError("projection requires bytes")
    if len(raw) > MAX_INPUT_BYTES:
        raise ValueError("projection input exceeds byte bound")
    try:
        values = _json(raw.decode("utf-8", errors="strict"))
    except (ValueError, UnicodeError, RecursionError):
        raise ValueError("matrix results are not bounded valid JSON") from None
    if not isinstance(values, list) or len(values) > 32:
        raise ValueError("matrix results require at most 32 rows")
    rows = []
    for index, value in enumerate(values, 1):
        try:
            row = _row(value)
        except (UnicodeError, ValueError, TypeError):
            row = None
        if row is not None:
            rows.append(dict(row, source_row=index))
    metadata = {
        "schema": "centeral-private-log-projection-v1", "kind": "matrix_results",
        "source_sha256": _sha(raw), "source_bytes": len(raw), "source_rows": len(values),
        "retained_rows": len(rows), "omitted_rows": len(values) - len(rows),
        "qualification_success_inferred": False,
    }
    projected = _dump({"metadata": metadata, "rows": rows})
    if len(projected) > MAX_OUTPUT_BYTES:
        raise ValueError("projection exceeds output byte bound")
    return projected, dict(metadata, projected_sha256=_sha(projected), projected_bytes=len(projected))

