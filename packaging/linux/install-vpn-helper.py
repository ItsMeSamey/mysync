#!/usr/bin/env python3
"""Explicit administrator setup for Centeral's fixed Linux VPN helper files.

This program does not elevate itself, run the helper, install system packages, change
routing/DNS/forwarding, stop a process, or remove configuration or runtime journals.
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import ipaddress
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shutil
import stat
import tempfile

STATE = Path("/var/lib/centeral/vpn-helper-install.json")
CONFIG = Path("/etc/centeral/vpn-helper.json")
RUNTIME = Path("/run/centeral-vpn")
FORMAT = "centeral.vpn-helper-install.v1"
CAPABILITY_PATH = Path("/usr/libexec/centeral-vpn-helper.capabilities.json")
CAPABILITY_FORMAT = "centeral.vpn-helper-capabilities.v1"
FILES = {
    "libexec/centeral-vpn-helper": (Path("/usr/libexec/centeral-vpn-helper"), 0o755),
    "polkit/com.smallthingz.centeral.vpn.policy": (Path("/usr/share/polkit-1/actions/com.smallthingz.centeral.vpn.policy"), 0o644),
    "polkit/com.smallthingz.centeral.vpn-client.policy": (Path("/usr/share/polkit-1/actions/com.smallthingz.centeral.vpn-client.policy"), 0o644),
}


def sha(path: Path) -> str:
    value = hashlib.sha256()
    with open_regular(path) as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            value.update(block)
    return value.hexdigest()


def open_regular(path: Path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError(f"Expected a regular file: {path}")
        return os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise


def read_json(path: Path, limit: int = 65536):
    with open_regular(path) as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"JSON exceeds its fixed bound: {path}")
    return json.loads(data)


def trusted_directory(path: Path, *, create: bool = False, mode: int = 0o755) -> None:
    if path == Path("/"):
        return
    trusted_directory(path.parent)
    try:
        item = path.lstat()
    except FileNotFoundError:
        if not create:
            raise
        path.mkdir(mode=mode)
        sync_directory(path.parent)
        item = path.lstat()
    if not stat.S_ISDIR(item.st_mode) or item.st_uid != 0 or item.st_mode & 0o022:
        raise ValueError(f"Expected a trusted root-owned directory: {path}")


def trusted_file(path: Path, mode: int | None = None) -> None:
    trusted_directory(path.parent)
    item = path.lstat()
    if not stat.S_ISREG(item.st_mode) or item.st_uid != 0 or item.st_nlink != 1 or item.st_mode & 0o022:
        raise ValueError(f"Expected an owned regular file: {path}")
    if mode is not None and stat.S_IMODE(item.st_mode) != mode:
        raise ValueError(f"Installed file mode changed: {path}")


def sync_directory(path: Path) -> None:
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def atomic_write(path: Path, content: bytes, mode: int) -> None:
    trusted_directory(path.parent)
    fd, temporary = tempfile.mkstemp(prefix=".centeral-vpn-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(content)
            os.fchmod(stream.fileno(), mode)
            os.fchown(stream.fileno(), 0, 0)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        sync_directory(path.parent)
    finally:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass


def write_state(state: dict) -> None:
    trusted_directory(STATE.parent, create=True, mode=0o700)
    if STATE.exists() or STATE.is_symlink():
        trusted_file(STATE, 0o600)
    atomic_write(STATE, (json.dumps(state, indent=2, sort_keys=True) + "\n").encode(), 0o600)


def validate_entries(entries: dict) -> dict:
    allowed = {str(path): mode for path, mode in FILES.values()}
    if not isinstance(entries, dict) or set(entries) - set(allowed):
        raise ValueError("Installation receipt contains an unknown destination")
    for path, record in entries.items():
        if not isinstance(record, dict) or set(record) != {"sha256", "mode"} or record["mode"] != allowed[path] or not re.fullmatch(r"[0-9a-f]{64}", record["sha256"]):
            raise ValueError("Installation receipt has an invalid file identity")
    return entries


def validate_projection(state: dict) -> dict | None:
    value = state.get("capability_projection")
    if value is None:
        return None
    if not isinstance(value, dict) or set(value) != {"owned", "pending"}:
        raise ValueError("Unknown optional capability ownership; preserve it")
    for record in value.values():
        if record is not None and (not isinstance(record, dict) or set(record) != {"sha256", "mode"}
                or record["mode"] != 0o644 or not isinstance(record["sha256"], str)
                or not re.fullmatch(r"[0-9a-f]{64}", record["sha256"])):
            raise ValueError("Invalid optional capability ownership; preserve it")
    return value


def projection_content(desired: dict, manifest: dict) -> bytes:
    declared = manifest.get("vpn_helper_capabilities", [])
    capabilities = ["device_name_aliases_v1"] if declared == ["device_name_aliases_v1"] else []
    body = {"format": CAPABILITY_FORMAT, "helper_sha256": desired[str(FILES["libexec/centeral-vpn-helper"][0])]["sha256"],
            "capabilities": capabilities}
    return (json.dumps(body, sort_keys=True) + "\n").encode()


def confirm_projection(value: dict | None) -> bool:
    if not CAPABILITY_PATH.exists() and not CAPABILITY_PATH.is_symlink():
        return True
    choices = [] if value is None else [record for record in value.values() if record is not None]
    if not choices:
        return False  # A legacy installer may have dropped its optional ownership field.
    trusted_file(CAPABILITY_PATH, 0o644)
    observed = sha(CAPABILITY_PATH)
    if not any(record["sha256"] == observed for record in choices):
        raise ValueError("Optional capability content changed; preserving it")
    return True


def prepare_projection(state: dict, content: bytes) -> dict | None:
    previous = validate_projection(state)
    if not confirm_projection(previous):
        return None  # Preserve an unowned sidecar; baseline helper installation still works.
    record = {"sha256": hashlib.sha256(content).hexdigest(), "mode": 0o644}
    if previous and previous["pending"] not in (None, record):
        raise ValueError("Reconcile the original pending capability projection first")
    return {"owned": previous["owned"] if previous else None, "pending": record}


def load_state() -> dict:
    if not STATE.exists() and not STATE.is_symlink():
        return {"format": FORMAT, "phase": "absent", "owned": {}}
    trusted_file(STATE, 0o600)
    state = read_json(STATE)
    if state.get("format") != FORMAT or state.get("phase") not in {"installed", "installing", "uninstalling", "removed"}:
        raise ValueError("Unknown installation receipt; preserve and reconcile it")
    validate_entries(state["owned"])
    if "pending" in state:
        validate_entries(state["pending"])
    validate_projection(state)
    return state


def validate_identity_bytes(value, length: int) -> None:
    if (not isinstance(value, list) or len(value) != length
            or any(type(byte) is not int or not 0 <= byte <= 255 for byte in value) or not any(value)):
        raise ValueError("Invalid terminal identity")


def validate_mesh_terminal(record: dict, allocation: str) -> None:
    """Mirror MeshRouteLease::close and HostBinding::new for the retained host lease."""
    if (not isinstance(record, dict) or set(record) != {"format", "host", "network_closed"}
            or record["format"] != "centeral.mesh.host.v1" or record["network_closed"] is not True):
        raise ValueError("An original mesh host has unresolved cleanup")
    host = record["host"]
    if not isinstance(host, dict) or set(host) != {
        "version", "lease", "account", "local_device", "provider_instance", "local", "mtu"
    }:
        raise ValueError("Unknown or incomplete mesh host binding")
    for key, length in (("lease", 16), ("account", 32), ("local_device", 32), ("provider_instance", 16)):
        validate_identity_bytes(host[key], length)
    if bytes(host["lease"]).hex() != allocation:
        raise ValueError("Mesh terminal belongs to another host lease")
    if (type(host["version"]) is not int or host["version"] != 1
            or type(host["mtu"]) is not int or not 576 <= host["mtu"] <= 1280):
        raise ValueError("Unsupported mesh host version or MTU")
    if (not isinstance(host["local"], str)
            or ipaddress.IPv4Address(host["local"]) not in ipaddress.IPv4Network("100.64.0.0/10")):
        raise ValueError("Invalid mesh host overlay address")


def validate_subnet_terminal(record: dict, allocation: str) -> None:
    """Mirror subnet_consumer's terminal Spec::new check, without live admission."""
    if (not isinstance(record, dict) or set(record) != {"format", "spec", "network_closed"}
            or record["format"] != "centeral.mesh.subnet.consumer.v1" or record["network_closed"] is not True):
        raise ValueError("An original subnet allocation has unresolved cleanup")
    fields = record["spec"]
    expected = {"family", "allocation", "role", "account", "local_device", "remote_device",
                "provider_instance", "session", "generation", "local_address", "consumer_address",
                "prefix", "mtu", "grant_revision", "publication_revision", "expires_at_ms", "underlays"}
    if not isinstance(fields, dict) or set(fields) != expected:
        raise ValueError("Unknown or incomplete subnet terminal binding")
    for key, length in (("allocation", 16), ("account", 32), ("local_device", 32),
                        ("remote_device", 32), ("provider_instance", 16)):
        validate_identity_bytes(fields[key], length)
    if (not re.fullmatch(r"[0-9a-f]{32}", allocation) or bytes(fields["allocation"]).hex() != allocation
            or fields["local_device"] == fields["remote_device"]
            or fields["family"] != "centeral.mesh.subnet.helper.v1"
            or fields["role"] not in ("consumer", "router") or type(fields["mtu"]) is not int or fields["mtu"] != 1280):
        raise ValueError("Subnet terminal identity differs from its directory or protocol")
    for key in ("generation", "grant_revision", "publication_revision", "expires_at_ms"):
        if type(fields[key]) is not int or not 1 <= fields[key] <= (1 << 64) - 1:
            raise ValueError("Invalid subnet terminal revision or expiry")
    session = fields["session"]
    if (not isinstance(session, str) or not 1 <= len(session.encode("utf-8")) <= 256
            or any(ord(char) < 32 or 127 <= ord(char) <= 159 for char in session)):
        raise ValueError("Invalid subnet terminal session")
    def address(value, *, ipv4=False):
        if not isinstance(value, str) or "%" in value:
            raise ValueError("Invalid subnet terminal address")
        return ipaddress.IPv4Address(value) if ipv4 else ipaddress.ip_address(value)
    local = address(fields["local_address"], ipv4=True)
    consumer = address(fields["consumer_address"], ipv4=True)
    overlay = ipaddress.IPv4Network("100.64.0.0/10")
    if local not in overlay or consumer not in overlay or (fields["role"] == "consumer") != (local == consumer):
        raise ValueError("Invalid subnet terminal overlay binding")
    prefix = fields["prefix"]
    if (not isinstance(prefix, dict) or set(prefix) != {"network", "length"}
            or type(prefix["length"]) is not int or not 1 <= prefix["length"] <= 32):
        raise ValueError("Invalid subnet terminal prefix")
    network = ipaddress.IPv4Network((address(prefix["network"], ipv4=True), prefix["length"]), strict=True)
    if any(network.overlaps(ipaddress.IPv4Network(block)) for block in
           ("0.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "224.0.0.0/4", "240.0.0.0/4")):
        raise ValueError("Forbidden subnet terminal prefix")
    underlays = fields["underlays"]
    if not isinstance(underlays, list) or not 1 <= len(underlays) <= 128:
        raise ValueError("Invalid subnet terminal underlays")
    parsed = [address(value) for value in underlays]
    if (len(set(parsed)) != len(parsed) or any(ip.is_unspecified or ip.is_multicast for ip in parsed)
            or any(ip in (local, consumer) or ip in network for ip in parsed if ip.version == 4)
            or local in network or consumer in network):
        raise ValueError("Overlapping or repeated subnet terminal underlays")


def terminal_record_metadata(item) -> None:
    if (not stat.S_ISREG(item.st_mode) or item.st_uid != 0 or item.st_nlink != 1
            or stat.S_IMODE(item.st_mode) != 0o600 or item.st_size > 32768):
        raise ValueError("Terminal record is not a bounded private root-owned regular file")


def read_terminal_record(path: Path) -> dict:
    # Retain the checked descriptor; a swapped FIFO cannot block the installer.
    trusted_file(path, 0o600)
    before = path.lstat()
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK)
    try:
        current = os.fstat(fd)
        terminal_record_metadata(current)
        if (current.st_dev, current.st_ino) != (before.st_dev, before.st_ino):
            raise ValueError("Terminal record changed before opening")
        with os.fdopen(fd, "rb") as stream:
            fd = None
            data = stream.read(32769)
            after = os.fstat(stream.fileno())
            terminal_record_metadata(after)
        named = path.lstat()
        if (len(data) > 32768 or (named.st_dev, named.st_ino) != (current.st_dev, current.st_ino)
                or (after.st_size, after.st_mtime_ns, after.st_ctime_ns)
                != (current.st_size, current.st_mtime_ns, current.st_ctime_ns)):
            raise ValueError("Terminal record changed during its bounded read")
        def unique_object(pairs):
            result = {}
            for key, value in pairs:
                if key in result:
                    raise ValueError("Repeated terminal field")
                result[key] = value
            return result
        return json.loads(data, object_pairs_hook=unique_object)
    finally:
        if fd is not None:
            os.close(fd)


def confirm_allocation_journals_closed(directory: Path, validate_terminal) -> None:
    trusted_directory(directory)
    if stat.S_IMODE(directory.lstat().st_mode) != 0o700:
        raise ValueError("Journal directory permissions differ")
    for count, allocation in enumerate(directory.iterdir()):
        if count >= 1024 or not re.fullmatch(r"[0-9a-f]{32}", allocation.name):
            raise ValueError("Unknown or excessive allocation journal inventory; preserve it")
        trusted_directory(allocation)
        if stat.S_IMODE(allocation.lstat().st_mode) != 0o700:
            raise ValueError("Allocation directory permissions differ")
        validate_terminal(read_terminal_record(allocation / "closed.json"), allocation.name)


def confirm_journals_closed() -> None:
    """Inspect exact terminal records only; never delete, adopt or recover a lease."""
    for entry in RUNTIME.iterdir():
        if entry.name == "allocator.lock":
            continue
        if entry.name == "subnet-consumers":
            confirm_allocation_journals_closed(entry, validate_subnet_terminal)
            continue
        if entry.name == "mesh-hosts":
            confirm_allocation_journals_closed(entry, validate_mesh_terminal)
            continue
        if entry.name == "clients":
            trusted_directory(entry)
            for allocation in entry.iterdir():
                if not re.fullmatch(r"[0-9a-f]{32}", allocation.name):
                    raise ValueError("Unknown client journal entry; preserve it")
                trusted_directory(allocation)
                terminal = allocation / "closed.json"
                trusted_file(terminal, 0o600)
                record = read_json(terminal, 32768)
                if record.get("format") != "centeral.vpn.client-allocation.v1" or record.get("phase") != "closed" or record.get("network_closed") is not True or record.get("underlay_released") is not True:
                    raise ValueError("An original client allocation has unresolved cleanup")
                allocation_id = record.get("offer", {}).get("allocation_id")
                if not isinstance(allocation_id, list) or len(allocation_id) != 16 or any(type(value) is not int or not 0 <= value <= 255 for value in allocation_id) or bytes(allocation_id).hex() != allocation.name:
                    raise ValueError("Client terminal record belongs to another allocation")
            continue
        if not re.fullmatch(r"[0-9a-f]{32}\.json", entry.name):
            raise ValueError(f"Unknown runtime record is retained: {entry.name}")
        trusted_file(entry, 0o600)
        record = read_json(entry, 8192)
        if not valid_exit_journal_version(record) or record.get("generation") != entry.stem or record.get("table") != "centeral_vpn_" + entry.stem or record.get("phase") != "closed" or record.get("host_dns_changed") is not False or record.get("global_forwarding_changed") is not False:
            raise ValueError("An original exit-host lease has unresolved cleanup")


def valid_exit_journal_version(record):
    """Schema compatibility only; caller still requires exact identity and closed resources."""
    version = record.get("version")
    if type(version) is not int:
        return False
    nonce = record.get("request_nonce")
    pair = record.get("ipv6")
    if version == 1:
        return nonce is None and pair is None
    if version == 2 and pair is not None:
        return False
    if version == 3:
        if not isinstance(pair, dict) or set(pair) != {"host", "client"}:
            return False
        try:
            if not isinstance(pair["host"], str) or not isinstance(pair["client"], str):
                return False
            host, client = ipaddress.IPv6Address(pair["host"]), ipaddress.IPv6Address(pair["client"])
            if host not in ipaddress.IPv6Network("fc00::/7") or int(host) & 3 != 1 or int(client) != int(host) + 1:
                return False
        except ValueError:
            return False
    return version in (2, 3) and isinstance(nonce, list) and len(nonce) == 16 and all(
        type(value) is int and 0 <= value <= 255 for value in nonce
    )


@contextlib.contextmanager
def allocator_lock():
    trusted_directory(RUNTIME, create=True, mode=0o700)
    if stat.S_IMODE(RUNTIME.stat().st_mode) != 0o700:
        raise ValueError("Existing runtime directory permissions differ; no repair attempted")
    lock = RUNTIME / "allocator.lock"
    fd = os.open(lock, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        trusted_file(lock, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        sync_directory(RUNTIME)
        confirm_journals_closed()
        yield
    finally:
        os.close(fd)



def validate_helper_component(package: Path, manifest: dict) -> None:
    if (manifest.get("component") != "vpn-helper" or manifest.get("build_features") != ["linux-backend"]
            or manifest.get("notice_roots") != ["centeral-vpn"] or manifest.get("profile") != "release"
            or not isinstance(manifest.get("cargo_lock_sha256"), str)
            or not re.fullmatch(r"[0-9a-f]{64}", manifest["cargo_lock_sha256"])):
        raise ValueError("Invalid VPN helper component identity")
    required = set(FILES) | {"install-vpn-helper.py", "vpn-helper.example.json", "README.md",
                            "share/LICENSE-APACHE", "share/LICENSE-MIT", "share/THIRD_PARTY_LICENSES.md",
                            "share/dependency-notices.json"}
    records = manifest.get("files")
    if not isinstance(records, dict) or not required <= records.keys():
        raise ValueError("Incomplete VPN helper component inventory")
    notice_paths = set()
    for relative, record in records.items():
        path = PurePosixPath(relative)
        if path.is_absolute() or ".." in path.parts or str(path) != relative:
            raise ValueError("Invalid component payload path")
        if relative not in required:
            if (len(path.parts) != 4 or path.parts[:2] != ("share", "dependency-notices")
                    or not re.fullmatch(r"[0-9a-f]{16}", path.parts[2])):
                raise ValueError("Unexpected component payload")
            notice_paths.add(relative)
        if (not isinstance(record, dict) or set(record) != {"bytes", "mode", "sha256"}
                or type(record["bytes"]) is not int or record["bytes"] < 0
                or type(record["mode"]) is not int
                or record["mode"] != (0o755 if relative == "libexec/centeral-vpn-helper" else 0o644)
                or not isinstance(record["sha256"], str) or not re.fullmatch(r"[0-9a-f]{64}", record["sha256"])):
            raise ValueError("Invalid component payload record")
        for parent in path.parents:
            if not stat.S_ISDIR((package / parent).lstat().st_mode):
                raise ValueError("Component payload ancestor is not a direct directory")
        actual = package / path
        info = actual.lstat()
        if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != record["mode"]
                or info.st_size != record["bytes"] or sha(actual) != record["sha256"]):
            raise ValueError("Component payload does not match its manifest")
    index = read_json(package / "share/dependency-notices.json", 16 * 1024 * 1024)
    if not isinstance(index, list) or sum(isinstance(row, dict) and row.get("name") == "centeral-vpn" for row in index) != 1:
        raise ValueError("Component notice index lacks its exact root")
    referenced = set()
    for row in index:
        if not isinstance(row, dict) or not isinstance(row.get("files"), list) or not row["files"]:
            raise ValueError("Component dependency has no notice files")
        for item in row["files"]:
            if (not isinstance(item, dict) or set(item) != {"path", "sha256"}
                    or not isinstance(item["path"], str) or item["path"] not in notice_paths
                    or item["sha256"] != records[item["path"]]["sha256"]):
                raise ValueError("Component notice reference does not match its payload")
            referenced.add(item["path"])
    if referenced != notice_paths:
        raise ValueError("Component notice inventory has unreferenced files")


def package_files(package: Path) -> tuple[dict, dict]:
    if (package / "INCOMPLETE").exists():
        raise ValueError("Release packaging is incomplete")
    manifest = read_json(package / "manifest.json", 16 * 1024 * 1024)
    if manifest.get("format") == "centeral.linux-vpn-helper.v1":
        validate_helper_component(package, manifest)
    elif manifest.get("format") != "centeral.linux-release.v1" or "component" in manifest:
        raise ValueError("Not a complete Centeral Linux VPN package")
    if set(manifest.get("vpn_helper", {})) != set(FILES):
        raise ValueError("Not a complete Centeral Linux VPN package")
    machine = platform.machine().lower()
    target = {"x86_64": "x86_64-unknown-linux-gnu", "amd64": "x86_64-unknown-linux-gnu",
              "aarch64": "aarch64-unknown-linux-gnu", "arm64": "aarch64-unknown-linux-gnu"}.get(machine)
    if target is None or manifest.get("target") != target:
        raise ValueError("Package target does not match this Linux host")
    desired = {}
    for source, (destination, mode) in FILES.items():
        if manifest["vpn_helper"][source] != {"destination": str(destination), "mode": mode}:
            raise ValueError("Package attempts to alter a fixed install destination")
        record = manifest["files"][source]
        path = package / source
        if path.stat().st_size != record["bytes"] or sha(path) != record["sha256"]:
            raise ValueError(f"Package payload does not match its manifest: {source}")
        desired[str(destination)] = {"sha256": record["sha256"], "mode": mode}
    return desired, manifest


def confirm_current(owned: dict, pending: dict | None = None, *, missing: bool = False) -> None:
    pending = pending or {}
    for destination in set(owned) | set(pending):
        path = Path(destination)
        if not path.exists() and not path.is_symlink():
            if destination in owned and not missing:
                raise ValueError(f"An installed file disappeared: {path}")
            continue
        choices = [record for record in (owned.get(destination), pending.get(destination)) if record]
        if not choices:
            raise ValueError(f"Refusing an unowned existing destination: {path}")
        trusted_file(path)
        observed = sha(path)
        mode = stat.S_IMODE(path.stat().st_mode)
        if not any(record["sha256"] == observed and record["mode"] == mode for record in choices):
            raise ValueError(f"Installed content changed; preserving it: {path}")


def install(package: Path) -> None:
    desired, manifest = package_files(package)
    with allocator_lock():
        state = load_state()
        if state["phase"] == "uninstalling":
            raise ValueError("Finish the existing uninstall before installing another package")
        pending = state.get("pending", {})
        if pending and pending != desired:
            raise ValueError("A different package installation is unresolved; retain its receipt")
        # A matching hash is not enough to adopt an unrecorded existing file.
        for destination in desired:
            path = Path(destination)
            if (path.exists() or path.is_symlink()) and destination not in state["owned"] and destination not in pending:
                raise ValueError(f"Existing destination is not owned by this installer: {path}")
        confirm_current(state["owned"], pending, missing=state["phase"] == "installing")
        for path, _ in FILES.values():
            trusted_directory(path.parent, create=True)
        capability_content = projection_content(desired, manifest)
        projection = prepare_projection(state, capability_content)
        state = {"format": FORMAT, "phase": "installing", "owned": state["owned"], "pending": desired,
                 "package_target": manifest["target"], "cargo_lock_sha256": manifest["cargo_lock_sha256"]}
        if projection is not None:
            state["capability_projection"] = projection
        write_state(state)  # Exact old/new identities survive partial installation.
        for source, (destination, mode) in FILES.items():
            fd, temporary = tempfile.mkstemp(prefix=".centeral-vpn-", dir=destination.parent)
            try:
                with os.fdopen(fd, "wb") as dst, open_regular(package / source) as src:
                    shutil.copyfileobj(src, dst, 1024 * 1024)
                    os.fchmod(dst.fileno(), mode)
                    os.fchown(dst.fileno(), 0, 0)
                    dst.flush()
                    os.fsync(dst.fileno())
                if sha(Path(temporary)) != desired[str(destination)]["sha256"]:
                    raise ValueError("Package payload changed during copying")
                confirm_current(state["owned"], desired, missing=True)
                os.replace(temporary, destination)
                sync_directory(destination.parent)
            finally:
                try:
                    os.unlink(temporary)
                except FileNotFoundError:
                    pass
        installed = {"format": FORMAT, "phase": "installed", "owned": desired,
                     "package_target": manifest["target"], "cargo_lock_sha256": manifest["cargo_lock_sha256"]}
        if projection is not None:
            if not confirm_projection(projection):
                raise ValueError("Optional capability destination changed; preserve original intent")
            atomic_write(CAPABILITY_PATH, capability_content, 0o644)
            installed["capability_projection"] = {"owned": projection["pending"], "pending": None}
        write_state(installed)
    print("VPN helper and both consent policies installed. Existing configuration and user data were preserved.")
    if projection is None:
        print("An unowned optional capability file was preserved, not updated. Canonical device names remain available; aliases depend on valid public metadata matching the installed helper.")
    if not CONFIG.exists():
        print("Configuration is absent. Review the example and explicitly run init-config before using VPN.")


def validate_configuration(config: dict) -> dict:
    required = {"pool_base", "pool_prefix", "max_lease_seconds"}
    if not isinstance(config, dict) or not required <= set(config) or set(config) - required - {"ipv6_pool"}:
        raise ValueError("Configuration must match the installed helper's exact schema")
    prefix, lifetime = config["pool_prefix"], config["max_lease_seconds"]
    if type(prefix) is not int or not 24 <= prefix <= 30 or type(lifetime) is not int or not 1 <= lifetime <= 86400:
        raise ValueError("Pool prefix must be /24 through /30; lifetime must be 1 through 86400 seconds")
    if not isinstance(config["pool_base"], str):
        raise ValueError("Pool base must be an IPv4 address string")
    address = ipaddress.IPv4Address(config["pool_base"])
    private = any(address in ipaddress.IPv4Network(block) for block in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10"))
    if not private or ipaddress.IPv4Network(f"{address}/{prefix}", strict=True).network_address != address:
        raise ValueError("Pool must be aligned and within private or carrier-grade NAT space")
    pool6 = config.get("ipv6_pool")
    if pool6 is not None:
        if not isinstance(pool6, dict) or set(pool6) != {"base", "prefix"}:
            raise ValueError("IPv6 pool must contain only base and prefix")
        if not isinstance(pool6["base"], str) or type(pool6["prefix"]) is not int or not 120 <= pool6["prefix"] <= 126:
            raise ValueError("IPv6 pool must be an aligned ULA /120 through /126")
        address6 = ipaddress.IPv6Address(pool6["base"])
        if address6 not in ipaddress.IPv6Network("fc00::/7"):
            raise ValueError("IPv6 pool must use unique-local address space")
        ipaddress.IPv6Network(f"{address6}/{pool6['prefix']}", strict=True)
    return config


def init_config(source: Path) -> None:
    config = validate_configuration(read_json(source, 8192))
    with allocator_lock():
        trusted_directory(CONFIG.parent, create=True, mode=0o700)
        fd, temporary = tempfile.mkstemp(prefix=".centeral-vpn-config-", dir=CONFIG.parent)
        try:
            with os.fdopen(fd, "wb") as stream:
                stream.write((json.dumps(config, indent=2, sort_keys=True) + "\n").encode())
                os.fchmod(stream.fileno(), 0o600)
                os.fchown(stream.fileno(), 0, 0)
                stream.flush()
                os.fsync(stream.fileno())
            # link publishes complete bytes exclusively: existing configuration is never replaced.
            os.link(temporary, CONFIG, follow_symlinks=False)
            os.unlink(temporary)
            sync_directory(CONFIG.parent)
        finally:
            try:
                os.unlink(temporary)
            except FileNotFoundError:
                pass
    print("Explicit helper configuration created. No forwarding, route or DNS setting was changed.")


def uninstall() -> None:
    with allocator_lock():
        state = load_state()
        if state["phase"] in {"absent", "removed"}:
            print("No installed helper files are owned by this receipt.")
            return
        if state["phase"] == "installing":
            raise ValueError("Reconcile the original partial installation first")
        confirm_current(state["owned"], missing=state["phase"] == "uninstalling")
        projection = validate_projection(state)
        owned_projection = projection is not None and any(projection.values())
        if owned_projection:
            confirm_projection(projection)
        state["phase"] = "uninstalling"
        write_state(state)
        if owned_projection and CAPABILITY_PATH.exists():
            confirm_projection(projection)
            CAPABILITY_PATH.unlink()
            sync_directory(CAPABILITY_PATH.parent)
        # Remove policy admission before the binary; no active lease is disturbed.
        for destination in sorted(state["owned"], key=lambda path: path.endswith("centeral-vpn-helper")):
            path = Path(destination)
            if path.exists():
                trusted_file(path, state["owned"][destination]["mode"])
                if sha(path) != state["owned"][destination]["sha256"]:
                    raise ValueError(f"Content changed during uninstall; preserving: {path}")
                path.unlink()
                sync_directory(path.parent)
        write_state({"format": FORMAT, "phase": "removed", "owned": {}, "removed": state["owned"]})
    print("Only receipt-owned helper/policy files were removed. Configuration, journals and user data remain.")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    install_args = actions.add_parser("install")
    install_args.add_argument("--package", type=Path, default=Path(__file__).resolve().parent)
    config_args = actions.add_parser("init-config")
    config_args.add_argument("--config", type=Path, required=True)
    actions.add_parser("uninstall")
    args = parser.parse_args()
    if os.getuid() != 0 or os.geteuid() != 0:
        parser.error("Run this setup explicitly through your normal administrator workflow; it never elevates itself")
    if args.action == "install":
        install(args.package.absolute())
    elif args.action == "init-config":
        init_config(args.config.absolute())
    else:
        uninstall()


if __name__ == "__main__":
    main()
