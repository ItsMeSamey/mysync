"""Pure/temp-file packaging checks. Never invoke an installer or privileged command."""
from __future__ import annotations

import importlib.util
import contextlib
import copy
import json
import os
from pathlib import Path
import re
import stat
import struct
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("centeral_vpn_installer", ROOT / "packaging/linux/install-vpn-helper.py")
assert SPEC is not None and SPEC.loader is not None
INSTALL = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(INSTALL)
PACKAGE_SPEC = importlib.util.spec_from_file_location("centeral_linux_packager", ROOT / "scripts/package-linux.py")
assert PACKAGE_SPEC is not None and PACKAGE_SPEC.loader is not None
PACKAGE = importlib.util.module_from_spec(PACKAGE_SPEC)
PACKAGE_SPEC.loader.exec_module(PACKAGE)


class SubnetPolicyTests(unittest.TestCase):
    def roles(self):
        source = (ROOT / "crates/centeral-vpn/src/subnet_helper/role.rs").read_text()
        return dict(re.findall(r'pub const (CONSUMER_ARGUMENT|ROUTER_ARGUMENT): &str = "([^"]+)";', source))

    def helper_path(self):
        source = (ROOT / "crates/centeral-vpn/src/helper/protocol.rs").read_text()
        match = re.search(r'pub const HELPER_PATH: &str = "([^"]+)";', source)
        self.assertIsNotNone(match)
        return match.group(1)

    def test_subnet_actions_bind_exact_roles_and_require_fresh_admin_consent(self):
        roles = self.roles()
        self.assertEqual(roles, {"CONSUMER_ARGUMENT": "--device-subnet-consumer-stdio-v1",
                                 "ROUTER_ARGUMENT": "--device-subnet-router-stdio-v1"})
        expected = {
            "com.smallthingz.centeral.vpn.client.device-subnet": (
                "com.smallthingz.centeral.vpn-client.policy", roles["CONSUMER_ARGUMENT"]),
            "com.smallthingz.centeral.vpn.device-subnet-router": (
                "com.smallthingz.centeral.vpn.policy", roles["ROUTER_ARGUMENT"]),
        }
        actions = {}
        routes = set()
        for policy in PACKAGE.POLICIES:
            tree = ET.parse(ROOT / "packaging/linux" / policy)
            self.assertEqual(tree.getroot().tag, "policyconfig")
            for action in tree.findall("action"):
                action_id = action.attrib["id"]
                self.assertNotIn(action_id, actions)
                annotations = [(item.attrib["key"], item.text) for item in action.findall("annotate")]
                values = dict(annotations)
                route = (values.get("org.freedesktop.policykit.exec.path"),
                         values.get("org.freedesktop.policykit.exec.argv1"))
                self.assertNotIn(route, routes)
                routes.add(route)
                actions[action_id] = (policy, action, annotations)
        for action_id, (policy, argument) in expected.items():
            with self.subTest(action=action_id):
                actual_policy, action, annotations = actions[action_id]
                self.assertEqual(actual_policy, policy)
                self.assertEqual(annotations, [
                    ("org.freedesktop.policykit.exec.path", self.helper_path()),
                    ("org.freedesktop.policykit.exec.argv1", argument),
                ])
                self.assertEqual(len(action.findall("defaults")), 1)
                self.assertEqual([(item.tag, item.text) for item in action.find("defaults")],
                    [("allow_any", "no"), ("allow_inactive", "no"), ("allow_active", "auth_admin")])
                self.assertTrue(action.findtext("description"))
                self.assertTrue(action.findtext("message"))

    def test_subnet_policies_use_existing_fixed_package_and_install_destinations(self):
        self.assertEqual(set(PACKAGE.POLICIES), {
            "com.smallthingz.centeral.vpn.policy", "com.smallthingz.centeral.vpn-client.policy"})
        for policy in PACKAGE.POLICIES:
            key = f"polkit/{policy}"
            expected = (f"/usr/share/polkit-1/actions/{policy}", 0o644)
            self.assertEqual(PACKAGE.INSTALL_PATHS[key], expected)
            self.assertEqual(INSTALL.FILES[key], (Path(expected[0]), expected[1]))
        helper = "libexec/centeral-vpn-helper"
        self.assertEqual(PACKAGE.INSTALL_PATHS[helper], (self.helper_path(), 0o755))
        self.assertEqual(INSTALL.FILES[helper], (Path(self.helper_path()), 0o755))


class AllocationJournalScanCases:
    @contextlib.contextmanager
    def fixture(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            directory = root / self.directory_name; directory.mkdir(mode=0o700)
            allocation = directory / ("01" * 16); allocation.mkdir(mode=0o700)
            terminal = allocation / "closed.json"
            fd = os.open(terminal, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "wb") as stream:
                stream.write(json.dumps(self.record()).encode())
            real_fstat = os.fstat
            def directory_check(path, **kwargs):
                self.assertTrue(path == root or root in path.parents)
                item = path.lstat()
                if not stat.S_ISDIR(item.st_mode) or item.st_uid != os.getuid() or item.st_mode & 0o022:
                    raise ValueError("Untrusted temporary directory")
            def file_check(path, mode=None):
                directory_check(path.parent)
                item = path.lstat()
                if (not stat.S_ISREG(item.st_mode) or item.st_uid != os.getuid() or item.st_nlink != 1
                        or mode is not None and stat.S_IMODE(item.st_mode) != mode):
                    raise ValueError("Untrusted temporary file")
            def root_owned_fd(fd):
                item = real_fstat(fd)
                return SimpleNamespace(**{key: 0 if key == "st_uid" else getattr(item, key) for key in
                    ("st_uid", "st_mode", "st_nlink", "st_size", "st_dev", "st_ino", "st_mtime_ns", "st_ctime_ns")})
            # Only root ownership/ancestor trust is modeled for this test's own
            # temporary tree; modes/types/link counts/descriptor reads remain real.
            with mock.patch.object(INSTALL, "RUNTIME", root), \
                    mock.patch.object(INSTALL, "trusted_directory", side_effect=directory_check), \
                    mock.patch.object(INSTALL, "trusted_file", side_effect=file_check), \
                    mock.patch.object(INSTALL.os, "fstat", side_effect=root_owned_fd):
                yield root, directory, allocation, terminal

    def test_terminal_metadata_rejects_foreign_owner_links_modes_and_types(self):
        base = {"st_uid": 0, "st_mode": stat.S_IFREG | 0o600, "st_nlink": 1, "st_size": 128}
        INSTALL.terminal_record_metadata(SimpleNamespace(**base))
        for key, value in (("st_uid", 1), ("st_nlink", 2), ("st_size", 32769),
                           ("st_mode", stat.S_IFREG | 0o644), ("st_mode", stat.S_IFIFO | 0o600)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                INSTALL.terminal_record_metadata(SimpleNamespace(**{**base, key: value}))

    def test_closed_inventory_preserves_all_existing_journal_bytes(self):
        with self.fixture() as (root, directory, allocation, terminal):
            history = allocation / "0001-operation.json"
            history.write_bytes(b'{"operation":"Close"}')
            before = {str(p.relative_to(root)): p.read_bytes() for p in root.rglob("*") if p.is_file()}
            INSTALL.confirm_journals_closed()
            self.assertEqual(before, {str(p.relative_to(root)): p.read_bytes() for p in root.rglob("*") if p.is_file()})

    def test_missing_truncated_oversized_duplicate_and_unknown_state_is_preserved(self):
        for payload in (b"{", b" " * 32769, b'{"format":"one","format":"two"}'):
            with self.subTest(payload=payload[:20]), self.fixture() as (_, _, _, terminal):
                terminal.write_bytes(payload)
                with self.assertRaises((ValueError, OSError)):
                    INSTALL.confirm_journals_closed()
                self.assertEqual(terminal.read_bytes(), payload)
        with self.fixture() as (root, directory, allocation, terminal):
            terminal.unlink()
            with self.assertRaises(FileNotFoundError):
                INSTALL.confirm_journals_closed()
            self.assertFalse(terminal.exists())
        with self.fixture() as (root, directory, allocation, terminal):
            unknown = directory / "unknown"; unknown.mkdir(mode=0o700)
            with self.assertRaises(ValueError):
                INSTALL.confirm_journals_closed()
            self.assertTrue(unknown.exists()); self.assertTrue(terminal.exists())
        with self.fixture() as (root, directory, allocation, terminal):
            unknown = root / "another-helper-state"; unknown.mkdir(mode=0o700)
            with self.assertRaises(ValueError):
                INSTALL.confirm_journals_closed()
            self.assertTrue(unknown.exists())

    def test_symlink_hardlink_fifo_and_wrong_directory_mode_are_refused(self):
        for kind in ("symlink", "hardlink", "fifo", "wide-file", "wide-directory", "symlink-directory"):
            with self.subTest(kind=kind), self.fixture() as (_, directory, allocation, terminal):
                original = terminal.read_bytes()
                if kind in ("symlink", "hardlink"):
                    retained = allocation / "retained.json"; terminal.rename(retained)
                    if kind == "symlink": terminal.symlink_to(retained.name)
                    else: os.link(retained, terminal)
                elif kind == "fifo":
                    terminal.unlink(); os.mkfifo(terminal, 0o600)
                elif kind in ("wide-file", "wide-directory"):
                    # Change ONLY the mode of the existing valid journal or its allocation.
                    file_case = kind == "wide-file"
                    target = terminal if file_case else allocation
                    private, wide = (0o600, 0o644) if file_case else (0o700, 0o755)
                    refusal = ("Untrusted temporary file|Terminal record is not a bounded private root-owned regular file"
                               if file_case else "Allocation directory permissions differ")
                    flags = os.O_RDONLY | os.O_NOFOLLOW | (0 if file_case else os.O_DIRECTORY)
                    fd = os.open(target, flags)
                    try:
                        for mode in (private, wide, private):
                            os.fchmod(fd, mode)  # creation modes alone are masked by the test runner's umask
                            self.assertEqual(stat.S_IMODE(target.lstat().st_mode), mode)
                            if mode == private:
                                INSTALL.confirm_journals_closed()
                            else:
                                with self.assertRaisesRegex(ValueError, refusal):
                                    INSTALL.confirm_journals_closed()
                    finally:
                        os.close(fd)
                    self.assertEqual(terminal.read_bytes(), original)
                    continue
                else:
                    linked = directory / ("02" * 16); linked.symlink_to(allocation.name, target_is_directory=True)
                with self.assertRaises((ValueError, OSError)):
                    INSTALL.confirm_journals_closed()
                self.assertTrue(terminal.exists() or terminal.is_symlink())

    def test_opened_replacement_is_not_adopted(self):
        with self.fixture() as (_, _, allocation, terminal):
            replacement = allocation / "replacement.json"
            fd = os.open(replacement, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "wb") as stream: stream.write(terminal.read_bytes())
            real_open = os.open
            def replaced(path, flags, *args, **kwargs):
                return real_open(replacement if path == terminal else path, flags, *args, **kwargs)
            with mock.patch.object(INSTALL.os, "open", side_effect=replaced), self.assertRaises(ValueError):
                INSTALL.confirm_journals_closed()
            self.assertEqual(terminal.read_bytes(), replacement.read_bytes())

    def test_inventory_checks_each_allocation_and_stops_at_helper_bound(self):
        with self.fixture() as (_, directory, allocation, _):
            original_iterdir = Path.iterdir
            for count in (1024, 1025):
                def entries(path):
                    if path == directory:
                        return iter([allocation] * count)
                    return original_iterdir(path)
                with self.subTest(count=count), mock.patch.object(Path, "iterdir", entries), \
                        mock.patch.object(INSTALL, "read_terminal_record", return_value=self.record()) as read:
                    if count == 1024:
                        INSTALL.confirm_journals_closed()
                    else:
                        with self.assertRaises(ValueError):
                            INSTALL.confirm_journals_closed()
                    self.assertEqual(read.call_count, 1024)

    def test_scan_rechecks_descriptor_ownership_and_stability(self):
        for change in ("foreign-owner", "changed-during-read"):
            with self.subTest(change=change), self.fixture() as (_, _, _, terminal):
                payload = terminal.read_bytes()
                current_stat = INSTALL.os.fstat
                calls = 0

                def changed_stat(fd):
                    nonlocal calls
                    item = current_stat(fd)
                    calls += 1
                    if change == "foreign-owner":
                        item.st_uid = 1
                    elif calls == 2:
                        item.st_ctime_ns += 1
                    return item

                with mock.patch.object(INSTALL.os, "fstat", side_effect=changed_stat), self.assertRaises(ValueError):
                    INSTALL.confirm_journals_closed()
                self.assertEqual(terminal.read_bytes(), payload)


class SubnetJournalTests(AllocationJournalScanCases, unittest.TestCase):
    directory_name = "subnet-consumers"

    def record(self, role="consumer"):
        return {"format": "centeral.mesh.subnet.consumer.v1", "network_closed": True, "spec": {
            "family": "centeral.mesh.subnet.helper.v1", "allocation": [1] * 16, "role": role,
            "account": [2] * 32, "local_device": [3] * 32, "remote_device": [4] * 32,
            "provider_instance": [5] * 16, "session": "closed-owned-session", "generation": 1,
            "local_address": "100.64.0.2" if role == "consumer" else "100.64.0.3",
            "consumer_address": "100.64.0.2", "prefix": {"network": "192.168.40.0", "length": 24},
            "mtu": 1280, "grant_revision": 1, "publication_revision": 1, "expires_at_ms": 1,
            "underlays": ["198.51.100.2", "2001:db8::2"]}}

    def test_closed_consumer_and_router_accept_expired_history_without_activating(self):
        for role in ("consumer", "router"):
            record = self.record(role)
            before = copy.deepcopy(record)
            INSTALL.validate_subnet_terminal(record, "01" * 16)
            self.assertEqual(record, before)

    def test_terminal_schema_rejects_unknown_malformed_and_foreign_bindings(self):
        changes = [
            ("network_closed", False), ("network_closed", "true"), ("format", "future-version"), ("extra", True),
        ]
        for key, value in changes:
            record = self.record(); record[key] = value
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                INSTALL.validate_subnet_terminal(record, "01" * 16)
        changes = [
            ("allocation", [0] * 16), ("allocation", [True] * 16), ("account", [256] * 32),
            ("provider_instance", [1] * 15), ("generation", True), ("generation", 1 << 64),
            ("grant_revision", 0), ("publication_revision", 1.0), ("expires_at_ms", 0),
            ("role", "other"), ("family", "other"), ("mtu", 1280.0),
            ("local_device", [4] * 32), ("local_address", "100.64.0.3"),
            ("consumer_address", "192.168.40.1"), ("session", ""), ("session", "\u00e9" * 129),
            ("session", "\u0085"), ("session", "\ud800"), ("extra", 1),
            ("prefix", {"network": "192.168.40.1", "length": 24}),
            ("prefix", {"network": "192.168.40.0", "length": True}),
            ("prefix", {"network": "0.0.0.0", "length": 0}),
            ("prefix", {"network": "100.0.0.0", "length": 8}),
            ("prefix", {"network": "192.168.40.0", "length": 24, "approved": True}),
            ("underlays", []), ("underlays", ["198.51.100.2"] * 129),
            ("underlays", ["198.51.100.2", "198.51.100.2"]),
            ("underlays", ["2001:db8::2", "2001:0db8:0:0:0:0:0:2"]),
            ("underlays", ["fe80::1%eth0"]), ("underlays", ["0.0.0.0"]),
            ("underlays", ["224.0.0.1"]), ("underlays", ["192.168.40.2"]),
            ("underlays", ["100.64.0.2"]), ("underlays", [1]),
        ]
        for key, value in changes:
            record = self.record(); record["spec"][key] = value
            with self.subTest(key=key, value=repr(value)), self.assertRaises(ValueError):
                INSTALL.validate_subnet_terminal(record, "01" * 16)
        with self.assertRaises(ValueError):
            INSTALL.validate_subnet_terminal(self.record(), "02" * 16)


class MeshJournalTests(AllocationJournalScanCases, unittest.TestCase):
    directory_name = "mesh-hosts"

    def record(self):
        return {"format": "centeral.mesh.host.v1", "network_closed": True, "host": {
            "version": 1, "lease": [1] * 16, "account": [2] * 32, "local_device": [3] * 32,
            "provider_instance": [4] * 16, "local": "100.64.0.0", "mtu": 576}}

    def test_scan_accepts_host_binding_boundaries_and_preserves_sibling_history(self):
        with self.fixture() as (_, directory, allocation, terminal):
            second = directory / ("02" * 16)
            second.mkdir(mode=0o700)
            host = self.record()
            host["host"].update(lease=[2] * 16, local="100.127.255.255", mtu=1280)
            other = second / "closed.json"
            other.write_text(json.dumps(host))
            other.chmod(0o600)
            history = allocation / "reserved.json"
            history.write_text(json.dumps({"host": self.record()["host"], "owner_pid": 123}))
            history.chmod(0o600)
            before = {path: path.read_bytes() for path in (terminal, other, history)}
            INSTALL.confirm_journals_closed()
            self.assertEqual({path: path.read_bytes() for path in before}, before)
            other.unlink()
            with self.assertRaises(FileNotFoundError):
                INSTALL.confirm_journals_closed()
            self.assertEqual(history.read_bytes(), before[history])

    def test_coexisting_mesh_and_subnet_allocations_require_their_own_terminals(self):
        with self.fixture() as (root, _, allocation, terminal):
            subnet = root / "subnet-consumers"
            subnet.mkdir(mode=0o700)
            other = subnet / allocation.name
            other.mkdir(mode=0o700)
            subnet_terminal = other / "closed.json"
            mesh_bytes = terminal.read_bytes()
            subnet_bytes = json.dumps(SubnetJournalTests().record("router")).encode()
            subnet_terminal.write_bytes(subnet_bytes)
            subnet_terminal.chmod(0o600)
            INSTALL.confirm_journals_closed()
            for target, wrong, original in ((terminal, subnet_bytes, mesh_bytes),
                                             (subnet_terminal, mesh_bytes, subnet_bytes)):
                with self.subTest(target=target):
                    target.write_bytes(wrong)
                    with self.assertRaises(ValueError):
                        INSTALL.confirm_journals_closed()
                    self.assertEqual(target.read_bytes(), wrong)
                    target.write_bytes(original)

    def test_scan_rejects_wrong_mesh_schema_binding_and_resource_state(self):
        with self.fixture() as (_, _, _, terminal):
            changes = [
                ("format", "centeral.mesh.subnet.consumer.v1"), ("network_closed", False),
                ("network_closed", 1), ("extra", 1), ("host", []),
                ("host.version", True), ("host.version", 1.0), ("host.version", 2),
                ("host.lease", [2] * 16), ("host.lease", [True] * 16),
                ("host.account", [0] * 32), ("host.account", [256] * 32),
                ("host.local_device", [0] * 32), ("host.provider_instance", [4] * 15),
                ("host.local", "100.63.255.255"), ("host.local", "100.128.0.0"),
                ("host.local", 1681915904), ("host.local", "::1"),
                ("host.mtu", 575), ("host.mtu", 1281), ("host.mtu", 576.0),
                ("host.unknown", "future"),
            ]
            for key, value in changes:
                with self.subTest(key=key, value=value):
                    record = self.record()
                    target = record["host"] if key.startswith("host.") else record
                    target[key.removeprefix("host.")] = value
                    payload = json.dumps(record).encode()
                    terminal.write_bytes(payload)
                    with self.assertRaises(ValueError):
                        INSTALL.confirm_journals_closed()
                    self.assertEqual(terminal.read_bytes(), payload)
            for key in self.record()["host"]:
                with self.subTest(missing=key):
                    record = self.record()
                    del record["host"][key]
                    terminal.write_text(json.dumps(record))
                    with self.assertRaises(ValueError):
                        INSTALL.confirm_journals_closed()

    def test_duplicate_host_field_cannot_hide_a_different_binding(self):
        with self.fixture() as (_, _, _, terminal):
            payload = terminal.read_bytes().replace(b'"version": 1', b'"version": 2, "version": 1')
            self.assertEqual(json.loads(payload), self.record())
            terminal.write_bytes(payload)
            with self.assertRaisesRegex(ValueError, "Repeated terminal field"):
                INSTALL.confirm_journals_closed()
            self.assertEqual(terminal.read_bytes(), payload)


class CanonicalUiNoticesTests(unittest.TestCase):
    COMPONENT = "https://github.com/SmallThingz/native-ui-components.git"
    TOOLKIT = "https://github.com/SmallThingz/native-ui.git"
    SCREEN = "smallthingz-centeral-stop-review"
    ADAPTER = "native-ui-iced"
    PANEL = "native-ui-panel-layout"
    SCREEN_DIR = "app/centeral/linux"
    ADAPTER_DIR = "adapters/iced"
    PANEL_DIR = "crates/native-ui-panel-layout"
    COMPONENT_GRANTS = ("LICENSE", "NOTICE", "LICENSES/GPL-3.0.txt")
    TOOLKIT_GRANTS = ("LICENSE-APACHE", "LICENSE-MIT")
    REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"

    @staticmethod
    def commit_fixture(directory, files):
        import hashlib
        import subprocess

        directory.mkdir()
        for relative, content in files.items():
            path = directory / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
        env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_AUTHOR_NAME="Notice fixture", GIT_AUTHOR_EMAIL="fixture@example.invalid",
                   GIT_COMMITTER_NAME="Notice fixture", GIT_COMMITTER_EMAIL="fixture@example.invalid")
        def git(*arguments):
            return subprocess.check_output(["git", *arguments], cwd=directory, env=env)
        git("init", "--quiet", "--template=", "--object-format=sha1")
        git("add", "--", ".")
        git("commit", "--quiet", "--no-gpg-sign", "-m", "Synthetic grant fixture")

        # Compute the fixture pin independently from the bytes committed above.
        fingerprint = hashlib.sha256(b"".join(
            relative.encode("utf-8") + b"\0" + hashlib.sha256(files[relative]).digest()
            for relative in sorted(files)
        )).hexdigest()
        return git("rev-parse", "HEAD").decode("ascii").strip(), fingerprint

    @contextlib.contextmanager
    def git_fixture(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            component, toolkit = base / "component", base / "toolkit"
            def manifest(name, version):
                return (f'[package]\nname = "{name}"\nversion = "{version}"\n'
                        'license = "Apache-2.0"\n').encode("ascii")
            component_revision, component_hash = self.commit_fixture(component, {
                **{path: f"component fixture {path}\n".encode() for path in self.COMPONENT_GRANTS},
                f"{self.SCREEN_DIR}/Cargo.toml": manifest(self.SCREEN, "0.1.0"),
                f"{self.SCREEN_DIR}/stop_review.rs": b"// synthetic stop presentation\n",
                f"{self.SCREEN_DIR}/overview.rs": b"// synthetic overview presentation\n",
                f"{self.SCREEN_DIR}/dashboard_shell.rs": b"// synthetic dashboard presentation\n",
                f"{self.SCREEN_DIR}/devices_home.rs": b"// synthetic devices home presentation\n",
                f"{self.SCREEN_DIR}/welcome.rs": b"// synthetic welcome presentation\n",
                f"{self.SCREEN_DIR}/pane_selector.rs": b"// synthetic pane selector presentation\n",
                f"{self.SCREEN_DIR}/apps_management.rs": b"// synthetic apps management presentation\n",
                f"{self.SCREEN_DIR}/app_services.rs": b"// synthetic app services presentation\n",
            })
            toolkit_revision, toolkit_hash = self.commit_fixture(toolkit, {
                **{path: f"toolkit fixture {path}\n".encode() for path in self.TOOLKIT_GRANTS},
                "Cargo.toml": b'[workspace]\nmembers = ["crates/native-ui-panel-layout"]\n',
                f"{self.ADAPTER_DIR}/Cargo.toml": manifest(self.ADAPTER, "0.5.1"),
                f"{self.ADAPTER_DIR}/Cargo.lock": b"version = 4\n",
                f"{self.ADAPTER_DIR}/src/lib.rs": b"// synthetic adapter\n",
                f"{self.ADAPTER_DIR}/tests/review_panel.rs": b"// synthetic review panel test\n",
                f"{self.PANEL_DIR}/Cargo.toml": manifest(self.PANEL, "0.5.1"),
                f"{self.PANEL_DIR}/src/lib.rs": b"// synthetic panel layout\n",
            })
            def package(name, version, repository, revision, directory):
                origin = f"git+{repository}?rev={revision}"
                return {
                    "id": f"{origin}#{name}@{version}", "name": name, "version": version,
                    "source": f"{origin}#{revision}", "license": "Apache-2.0",
                    "manifest_path": str(directory / "Cargo.toml"),
                }
            screen = package(self.SCREEN, "0.1.0", self.COMPONENT, component_revision,
                             component / self.SCREEN_DIR)
            adapter = package(self.ADAPTER, "0.5.1", self.TOOLKIT, toolkit_revision,
                              toolkit / self.ADAPTER_DIR)
            panel = package(self.PANEL, "0.5.1", self.TOOLKIT, toolkit_revision,
                            toolkit / self.PANEL_DIR)
            with (
                mock.patch.object(PACKAGE, "UI_COMPONENT_REV", component_revision),
                mock.patch.object(PACKAGE, "UI_NATIVE_REV", toolkit_revision),
                mock.patch.object(PACKAGE, "UI_COMPONENT_HASH", component_hash),
                mock.patch.object(PACKAGE, "UI_NATIVE_HASH", toolkit_hash),
            ):
                yield base, (screen, adapter, panel)

    def test_canonical_notice_writer_emits_exact_committed_grants_per_package(self):
        with self.git_fixture() as (base, packages):
            output = base / "output"
            component = {base / "component" / path for path in self.COMPONENT_GRANTS}
            toolkit = {base / "toolkit" / path for path in self.TOOLKIT_GRANTS}
            expected = dict(zip((row["name"] for row in packages), (component, toolkit, toolkit)))
            PACKAGE.package_selected_dependency_notices(packages, output)
            rows = json.loads((output / "share/dependency-notices.json").read_text())
            self.assertCountEqual([row["name"] for row in rows], expected.keys())
            for row in rows:
                with self.subTest(package=row["name"]):
                    self.assertEqual(row["license_expression"], "Apache-2.0")
                    copied = {(output / item["path"]).name[3:]: (output / item["path"]).read_bytes()
                              for item in row["files"]}
                    self.assertEqual(copied, {path.name: path.read_bytes()
                                              for path in expected[row["name"]]})
                    self.assertEqual(len(row["files"]), len(expected[row["name"]]))

    def test_reserved_git_identity_cannot_fall_back_to_unrelated_notices(self):
        with self.git_fixture() as (base, (screen, adapter, panel)):
            source = screen["source"]
            wrong_revision = "0" * 40
            other = base / "component" / "app" / "unrelated"
            other.mkdir()
            (other / "Cargo.toml").write_bytes(Path(screen["manifest_path"]).read_bytes())
            changes = (
                ("url", screen, {"source": source.replace(self.COMPONENT, self.TOOLKIT)}),
                ("requested revision", screen, {"source": source.split("?rev=")[0]
                  + f"?rev={wrong_revision}#{source.split('#')[1]}"}),
                ("resolved revision", screen, {"source": source.split("#")[0] + "#" + wrong_revision}),
                ("path source", screen, {"source": None}),
                ("unknown package from reviewed source", screen, {"name": "unrelated"}),
                ("wrong name in same source", adapter, {"name": self.PANEL}),
                ("wrong manifest", screen, {"manifest_path": str(other / "Cargo.toml")}),
                ("wrong version", panel, {"version": "0.5.2"}),
                ("wrong license", adapter, {"license": "MIT"}),
                ("license file override", adapter, {"license_file": "../../LICENSE-MIT"}),
            )
            for case, package, patch in changes:
                with self.subTest(case=case), self.assertRaises(ValueError):
                    PACKAGE.canonical_ui_notices({**package, **patch})
            self.assertIsNone(PACKAGE.canonical_ui_notices({
                **screen, "name": "unrelated", "source": self.REGISTRY,
            }))

    def test_edited_symlinked_or_extra_reviewed_files_are_rejected(self):
        with self.git_fixture() as (base, (screen, adapter, panel)):
            cases = (
                (screen, "component", f"{self.SCREEN_DIR}/overview.rs", False),
                (screen, "component", f"{self.SCREEN_DIR}/dashboard_shell.rs", False),
                (screen, "component", f"{self.SCREEN_DIR}/devices_home.rs", False),
                (screen, "component", f"{self.SCREEN_DIR}/welcome.rs", False),
                (screen, "component", f"{self.SCREEN_DIR}/pane_selector.rs", False),
                (screen, "component", f"{self.SCREEN_DIR}/apps_management.rs", False),
                (screen, "component", f"{self.SCREEN_DIR}/app_services.rs", False),
                (screen, "component", "LICENSES/GPL-3.0.txt", True),
                (adapter, "toolkit", "Cargo.toml", False),
                (adapter, "toolkit", f"{self.ADAPTER_DIR}/src/lib.rs", True),
                (panel, "toolkit", f"{self.PANEL_DIR}/src/lib.rs", False),
                (panel, "toolkit", "LICENSE-APACHE", False),
            )
            for package, directory, relative, symlink in cases:
                with self.subTest(file=relative, symlink=symlink):
                    path = base / directory / relative
                    original = path.read_bytes()
                    try:
                        if symlink:
                            target = base / "identical-bytes"
                            target.write_bytes(original)
                            path.unlink()
                            path.symlink_to(target)
                        else:
                            path.write_bytes(original + b"changed\n")
                        with self.assertRaises(ValueError):
                            PACKAGE.canonical_ui_notices(package)
                    finally:
                        if path.is_symlink():
                            path.unlink()
                        path.write_bytes(original)
            for package in (screen, adapter, panel):
                rogue = Path(package["manifest_path"]).with_name("build.rs")
                with self.subTest(package=package["name"], extra=rogue.name):
                    rogue.write_bytes(b"// not in the pinned package namespace\n")
                    try:
                        with self.assertRaises(ValueError):
                            PACKAGE.canonical_ui_notices(package)
                    finally:
                        rogue.unlink()

    def test_selected_desktop_requires_active_exact_ui_chain(self):
        with self.git_fixture() as (_, (screen, adapter, panel)):
            rows = [screen, adapter, panel]
            root = f"path+{PACKAGE.ROOT.as_uri()}#centeral@0.1.0"
            packages = {row["id"]: row for row in rows}
            packages[root] = {"id": root, "name": "centeral", "version": "0.1.0",
                              "source": None, "manifest_path": str(PACKAGE.ROOT / "Cargo.toml")}
            registry_ids = []
            for name, version in (("iced_core", "0.14.0"), ("iced_widget", "0.14.2")):
                key = f"{self.REGISTRY}#{name}@{version}"
                packages[key] = {"id": key, "name": name, "version": version, "source": self.REGISTRY}
                registry_ids.append(key)
            core, widget = registry_ids
            screen_id, adapter_id, panel_id = [row["id"] for row in rows]
            edges = {root: {screen_id}, screen_id: {adapter_id, core, widget},
                     adapter_id: {panel_id, core}, panel_id: set(), core: set(), widget: set()}
            selected = set(packages)
            PACKAGE.canonical_ui_graph(packages, selected, edges, {root})

            for start, end in ((root, screen_id), (screen_id, adapter_id), (adapter_id, panel_id)):
                disconnected = {**edges, start: edges[start] - {end}}
                with self.subTest(edge=(start, end)), self.assertRaises(ValueError):
                    PACKAGE.canonical_ui_graph(packages, selected, disconnected, {root})
            impostor = {**packages, core: {**packages[core], "source": None}}
            with self.assertRaises(ValueError):
                PACKAGE.canonical_ui_graph(impostor, selected, edges, {root})

            target = 'cfg(target_os = "linux")'
            desktop = {**packages[root],
                       "dependencies": [{"name": self.SCREEN, "rename": None, "optional": True,
                                         "kind": None, "target": target}],
                       "features": {"desktop": [f"{self.SCREEN}?/default"]}}
            resolved = {"name": self.SCREEN.replace("-", "_"), "pkg": screen_id,
                        "dep_kinds": [{"kind": None, "target": target}]}
            active = {screen_id} if PACKAGE.dependency_enabled(
                desktop, {"features": ["desktop"]}, resolved, screen
            ) else set()
            self.assertEqual(active, set())
            with self.assertRaises(ValueError):
                PACKAGE.canonical_ui_graph({**packages, root: desktop}, {root}, {root: active}, {root})

    def test_full_linux_requires_desktop_even_when_helper_graph_has_no_ui(self):
        with self.git_fixture() as (base, ui_packages):
            directory = PACKAGE.ROOT / "crates/centeral-vpn"
            helper = {"id": "helper", "name": "centeral-vpn", "source": None,
                      "manifest_path": str(directory / "Cargo.toml"), "dependencies": []}
            metadata = {"packages": [helper, *ui_packages],
                        "resolve": {"nodes": [{"id": "helper", "deps": [], "features": []}]}}
            with mock.patch.object(PACKAGE, "package_selected_dependency_notices") as emit:
                with self.assertRaisesRegex(ValueError, "desktop UI graph"):
                    PACKAGE.package_dependency_notices(metadata, base, require_desktop_ui=True)
                emit.assert_not_called()
                PACKAGE.package_dependency_notices(metadata, base, root_packages=("centeral-vpn",))
                emit.assert_called_once_with([helper], base)
            self.assertIsNone(PACKAGE.canonical_ui_notices(helper))

            # The same centeral root needs the chain for desktop, but not TUI alone.
            root = {"id": "app", "name": "centeral", "source": None,
                    "manifest_path": str(PACKAGE.ROOT / "Cargo.toml"), "dependencies": []}
            node = {"id": "app", "deps": [], "features": ["desktop"]}
            metadata["packages"].append(root)
            metadata["resolve"]["nodes"].append(node)
            with mock.patch.object(PACKAGE, "package_selected_dependency_notices") as emit:
                with self.assertRaisesRegex(ValueError, "desktop UI graph"):
                    PACKAGE.package_dependency_notices(metadata, base, root_packages=("centeral",))
                emit.assert_not_called()
                node["features"] = ["tui"]
                PACKAGE.package_dependency_notices(metadata, base, root_packages=("centeral",))
                emit.assert_called_once_with([root], base)

    def test_build_only_or_inactive_normal_edges_cannot_supply_desktop(self):
        # Cargo can merge normal + build dep_kinds in one resolved package edge.
        # The build edge remains in the notice closure in every rejected case.
        with self.git_fixture() as (base, (screen, adapter, panel)):
            core, widget = "iced_core", "iced_widget"
            rows = [{"id": "main", "name": "centeral", "source": None,
                     "manifest_path": str(PACKAGE.ROOT / "Cargo.toml")},
                    screen, adapter, panel,
                    {"id": core, "name": core, "version": "0.14.0", "source": self.REGISTRY},
                    {"id": widget, "name": widget, "version": "0.14.2", "source": self.REGISTRY}]
            packages = {r["id"]: {**r, "dependencies": [], "features": {}} for r in rows}
            packages["main"]["features"] = {"desktop": []}
            nodes = {k: {"id": k, "deps": [], "features": ["desktop"] if k == "main" else []}
                     for k in packages}
            one, two, three = [row["id"] for row in (screen, adapter, panel)]
            edges = [("main", one), (one, two), (two, three), (one, core), (one, widget), (two, core)]
            records = []
            for src, dst in edges:
                name = packages[dst]["name"]
                declaration = {"name": name, "kind": None, "target": None, "optional": False}
                kind = {"kind": None, "target": None}
                packages[src]["dependencies"].append(declaration)
                nodes[src]["deps"].append({"name": name.replace("-", "_"), "pkg": dst, "dep_kinds": [kind]})
                records.append((src, declaration, nodes[src]["deps"][-1]))
            metadata = {"packages": list(packages.values()), "resolve": {"nodes": list(nodes.values())}}
            with mock.patch.object(PACKAGE, "package_selected_dependency_notices") as emit:
                PACKAGE.package_dependency_notices(metadata, base, require_desktop_ui=True)
                self.assertEqual({p["id"] for p in emit.call_args.args[0]}, set(packages))
                emit.reset_mock()
                for src, decl, dep in records:
                    normal, = dep["dep_kinds"]
                    build = {**decl, "kind": "build"}
                    declarations = packages[src]["dependencies"]
                    declarations.remove(decl)
                    declarations.append(build)
                    dep["dep_kinds"] = [{**normal, "kind": "build"}]
                    with self.subTest(dep=dep["name"], role="build-only"), self.assertRaisesRegex(
                            ValueError, "dependency chain"):
                        PACKAGE.package_dependency_notices(metadata, base, require_desktop_ui=True)
                    # Same package id, but only its build declaration is active.
                    decl["optional"] = True
                    declarations.append(decl)
                    dep["dep_kinds"].append(normal)
                    with self.subTest(dep=dep["name"], role="inactive-normal"), self.assertRaisesRegex(
                            ValueError, "dependency chain"):
                        PACKAGE.package_dependency_notices(metadata, base, require_desktop_ui=True)
                    emit.assert_not_called()
                    decl["optional"] = False
                    declarations.remove(build)
                    dep["dep_kinds"] = [normal]


class NoticeAttributionTests(unittest.TestCase):
    def metadata(self, directory):
        return {"packages": [{"id": "local-package", "name": "centeral", "version": "0.0.0",
                "source": None, "license": "MIT", "manifest_path": str(directory / "Cargo.toml")}],
                "resolve": {"nodes": [{"id": "local-package", "deps": []}]}}

    def test_explicit_notice_roots_fail_on_absent_or_ambiguous_package(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            metadata = self.metadata(base)
            for roots in ((), ("missing",), ("centeral", "centeral")):
                with self.subTest(roots=roots), self.assertRaisesRegex(ValueError, "Explicit notice roots"):
                    PACKAGE.package_dependency_notices(metadata, base / "output", root_packages=roots)
            metadata["packages"].append({**metadata["packages"][0], "id": "second"})
            with self.assertRaisesRegex(ValueError, "Explicit notice roots"):
                PACKAGE.package_dependency_notices(metadata, base / "output", root_packages=("centeral",))
            self.assertFalse((base / "output").exists())

    def test_optional_notice_edge_uses_features_not_resolve_presence(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            root, dependency = base / "repository", base / "optional"
            root.mkdir()
            dependency.mkdir()
            (root / "LICENSE").write_text("root MIT license")
            (root / "NOTICE").write_text("root attribution")
            metadata = self.metadata(root)
            package = metadata["packages"][0]
            package["license"] = "MIT"
            package["dependencies"] = [{"name": "actual-package", "rename": "extra-dep",
                "optional": True, "kind": None, "target": None}]
            package["features"] = {"weak": ["extra-dep?/std"], "direct": ["dep:extra-dep"],
                "strong": ["extra-dep/std"], "alias": ["direct"], "extra-dep": ["dep:extra-dep"]}
            metadata["packages"].append({"id": "optional", "name": "actual-package", "version": "1",
                "source": "registry", "license": "MIT", "manifest_path": str(dependency / "Cargo.toml")})
            node = metadata["resolve"]["nodes"][0]
            node["deps"] = [{"name": "extra_dep", "pkg": "optional",
                "dep_kinds": [{"kind": None, "target": None}]}]
            metadata["resolve"]["nodes"].append({"id": "optional", "deps": [], "features": ["std"]})
            node["features"] = ["weak"]
            with mock.patch.object(PACKAGE, "ROOT", root):
                PACKAGE.package_dependency_notices(metadata, base / "weak")
                index = json.loads((base / "weak/share/dependency-notices.json").read_text())
                self.assertEqual([item["name"] for item in index], ["centeral"])
                for feature in ("direct", "strong", "alias", "extra-dep"):
                    node["features"] = [feature]
                    with self.subTest(feature=feature), self.assertRaisesRegex(ValueError, "No actual license file"):
                        PACKAGE.package_dependency_notices(metadata, base / feature)
                package["dependencies"][0]["optional"] = False
                node["features"] = []
                with self.assertRaisesRegex(ValueError, "No actual license file"):
                    PACKAGE.package_dependency_notices(metadata, base / "required")
                (dependency / "LICENSE-MIT").write_text("actual dependency license")
                PACKAGE.package_dependency_notices(metadata, base / "licensed")
                index = json.loads((base / "licensed/share/dependency-notices.json").read_text())
                self.assertEqual({item["name"] for item in index}, {"centeral", "actual-package"})
                # Unrenamed Cargo package and library-target names can differ.
                package["dependencies"][0].update(rename=None, optional=True)
                package["features"]["custom"] = ["dep:actual-package"]
                node["deps"][0]["name"] = "custom_library"
                node["features"] = ["custom"]
                PACKAGE.package_dependency_notices(metadata, base / "library-name")
                index = json.loads((base / "library-name/share/dependency-notices.json").read_text())
                self.assertEqual({item["name"] for item in index}, {"centeral", "actual-package"})
                package["dependencies"][0]["kind"] = "dev"
                node["deps"][0]["dep_kinds"] = [{"kind": "dev", "target": None}]
                PACKAGE.package_dependency_notices(metadata, base / "dev-only")
                index = json.loads((base / "dev-only/share/dependency-notices.json").read_text())
                self.assertEqual([item["name"] for item in index], ["centeral"])
                package["dependencies"].append({**package["dependencies"][0], "kind": "build"})
                node["deps"][0]["dep_kinds"].append({"kind": "build", "target": None})
                PACKAGE.package_dependency_notices(metadata, base / "mixed-build-dev")
                index = json.loads((base / "mixed-build-dev/share/dependency-notices.json").read_text())
                self.assertEqual({item["name"] for item in index}, {"centeral", "actual-package"})
                node["features"] = ["unknown-feature"]
                with self.assertRaisesRegex(ValueError, "Unknown resolved feature"):
                    PACKAGE.package_dependency_notices(metadata, base / "unknown-feature")
                package["features"]["unknown-edge"] = ["dep:missing-dependency"]
                node["features"] = ["unknown-edge"]
                with self.assertRaisesRegex(ValueError, "Unknown activated dependency"):
                    PACKAGE.package_dependency_notices(metadata, base / "unknown-edge")

    def test_external_path_package_cannot_inherit_an_unrelated_parent_license(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            repository, external = base / "repository", base / "external"
            repository.mkdir()
            external.mkdir()
            (base / "LICENSE-MIT").write_text("unrelated enclosing license")
            with mock.patch.object(PACKAGE, "ROOT", repository), self.assertRaises(ValueError):
                PACKAGE.package_dependency_notices(self.metadata(external), base / "output")
            self.assertFalse((base / "output").exists())

    def test_workspace_package_can_copy_its_actual_repository_license(self):
        with tempfile.TemporaryDirectory() as temporary:
            repository = Path(temporary) / "repository"
            package = repository / "crates/centeral-core"
            package.mkdir(parents=True)
            license_text = b"actual repository license bytes\n"
            (repository / "LICENSE").write_bytes(license_text)
            (repository / "NOTICE").write_bytes(b"actual repository attribution\n")
            output = Path(temporary) / "output"
            metadata = self.metadata(package)
            metadata["packages"][0].update(name="centeral-core", license="MIT")
            with mock.patch.object(PACKAGE, "ROOT", repository):
                PACKAGE.package_dependency_notices(metadata, output, root_packages=("centeral-core",))
            index = json.loads((output / "share/dependency-notices.json").read_text())
            self.assertEqual((output / index[0]["files"][0]["path"]).read_bytes(), license_text)


    @contextlib.contextmanager
    def declared_supplement_fixture(self, package_name="hypercore_schema", package_version="0.2.0"):
        # Synthetic source files keep these unit tests independent of registry caches.
        # Only their fingerprints are mocked; license/provenance/output bytes are real.
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            repository, source = base / "repository", base / "published-crate"
            relative = f"third_party/{package_name}-{package_version}"
            supplement = repository / relative
            supplement.mkdir(parents=True)
            note_bytes = (ROOT / relative / "PACKAGE-NOTICE.json").read_bytes()
            (supplement / "PACKAGE-NOTICE.json").write_bytes(note_bytes)
            note = json.loads(note_bytes)
            filenames = ("LICENSE-APACHE-2.0.txt",) if package_name == "hypercore_schema" else ("LICENSE-MIT", "LICENSE-APACHE")
            for name in filenames:
                (supplement / name).write_bytes((ROOT / relative / name).read_bytes())
            expected = {}
            for name, fingerprint in note["source_fingerprints"].items():
                path = source / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("synthetic " + name + "\n")
                expected[path] = fingerprint
            lock = repository / "Cargo.lock"
            record = "[[package]]\n" + "".join(key + " = " + json.dumps(value) + "\n" for key, value in (
                ("name", package_name), ("version", package_version),
                ("source", note["registry_source"]), ("checksum", note["registry_checksum"])))
            if package_name == "hypercore_schema":
                record += "dependencies = [\n" + "".join(" " + json.dumps(value) + ",\n" for value in (
                    "blake2 0.10.6", "byteorder", "compact-encoding", "ed25519-dalek 2.2.0",
                    "flat-tree 6.0.0", "merkle-tree-stream", "pretty-hash")) + "]\n"
            lock.write_text("# This file is automatically @generated by Cargo.\nversion = 4\n\n" + record)
            package = {"id": note["registry_source"] + f"#{package_name}@{package_version}",
                       "name": package_name, "version": package_version,
                       "source": note["registry_source"], "license": note["declared_license"],
                       "repository": note["repository_declared"], "authors": note["authors_declared"],
                       "manifest_path": str(source / "Cargo.toml")}
            metadata = {"packages": [package], "resolve": {"nodes": [{"id": package["id"], "deps": []}]}}
            actual_digest = PACKAGE.digest
            def source_digest(path):
                PACKAGE.regular(path)
                return expected[path] if path in expected else actual_digest(path)
            with mock.patch.object(PACKAGE, "ROOT", repository), mock.patch.object(
                PACKAGE, "digest", side_effect=source_digest
            ) as observed:
                yield base, package, metadata, expected, observed

    def test_declared_apache_supplement_preserves_text_expression_and_real_notice(self):
        with self.declared_supplement_fixture() as (base, package, metadata, expected, observed):
            source = Path(package["manifest_path"]).parent
            notice = b"Actual upstream NOTICE; retain these exact bytes.\n"
            (source / "NOTICE").write_bytes(notice)
            output = base / "output"
            PACKAGE.package_dependency_notices(metadata, output, root_packages=("hypercore_schema",))
            row, = json.loads((output / "share/dependency-notices.json").read_text())
            self.assertEqual(row["license_expression"], "MIT OR Apache-2.0")
            self.assertEqual(row["selected_distribution_license"], "Apache-2.0")
            self.assertEqual(row["license_provenance"]["authors_declared"], [])
            copied = {(output / item["path"]).name[3:]: (output / item["path"]).read_bytes()
                      for item in row["files"]}
            self.assertEqual(copied["NOTICE"], notice)
            self.assertEqual(copied["LICENSE-APACHE-2.0.txt"],
                             (ROOT / "third_party/hypercore_schema-0.2.0/LICENSE-APACHE-2.0.txt").read_bytes())
            for name in ("Cargo.toml.orig", "README.md", "CHANGELOG.md"):
                self.assertEqual(copied[name], (source / name).read_bytes())
            for path in expected:
                observed.assert_any_call(path)
            self.assertNotIn(str(base), json.dumps(row))

    def test_declared_supplement_rejects_changed_package_identity_or_declaration(self):
        for field, value in (("name", "unrelated"), ("version", "0.2.1"), ("source", "registry+other"),
                             ("id", "different-id"), ("license", "MIT"),
                             ("repository", "https://example.invalid"), ("authors", ["invented"])):
            with self.subTest(field=field), self.declared_supplement_fixture() as (base, package, metadata, _, _):
                package[field] = value
                metadata["resolve"]["nodes"][0]["id"] = package["id"]
                with self.assertRaises(ValueError):
                    PACKAGE.package_dependency_notices(metadata, base / "output", root_packages=(package["name"],))
                self.assertFalse((base / "output").exists())

    def test_declared_supplement_rejects_each_changed_source_fingerprint(self):
        names = json.loads((ROOT / "third_party/hypercore_schema-0.2.0/PACKAGE-NOTICE.json").read_text())["source_fingerprints"]
        for name in names:
            with self.subTest(name=name), self.declared_supplement_fixture() as (base, package, metadata, expected, _):
                expected[Path(package["manifest_path"]).parent / name] = "0" * 64
                with self.assertRaisesRegex(ValueError, "source mismatch"):
                    PACKAGE.package_dependency_notices(metadata, base / "output", root_packages=("hypercore_schema",))
                self.assertFalse((base / "output").exists())

    def test_declared_supplement_requires_exact_unique_generated_lock_record(self):
        transformations = {
            "missing": lambda text: text.replace('name = "hypercore_schema"', 'name = "other"'),
            "duplicate": lambda text: text + text[text.index("[[package]]"):],
            "other-version-duplicate": lambda text: text + text[text.index("[[package]]"):].replace('version = "0.2.0"', 'version = "0.2.1"'),
            "version": lambda text: text.replace('version = "0.2.0"', 'version = "0.2.1"'),
            "source": lambda text: text.replace("crates.io-index", "other-index"),
            "dependency": lambda text: text.replace("pretty-hash", "other-dependency"),
            "layout": lambda text: text.replace('name = "hypercore_schema"', 'name="hypercore_schema"'),
            "duplicate-checksum": lambda text: text + 'checksum = "other"\n',
        }
        for name, transform in transformations.items():
            with self.subTest(change=name), self.declared_supplement_fixture() as (base, _, metadata, _, _):
                lock = base / "repository/Cargo.lock"
                lock.write_text(transform(lock.read_text()))
                with self.assertRaises(ValueError):
                    PACKAGE.package_dependency_notices(metadata, base / "output", root_packages=("hypercore_schema",))
                self.assertFalse((base / "output").exists())

    def test_declared_supplement_rejects_changed_lock_provenance_or_canonical_text(self):
        for relative in ("Cargo.lock", "third_party/hypercore_schema-0.2.0/PACKAGE-NOTICE.json",
                         "third_party/hypercore_schema-0.2.0/LICENSE-APACHE-2.0.txt"):
            with self.subTest(path=relative), self.declared_supplement_fixture() as (base, _, metadata, _, _):
                path = base / "repository" / relative
                if relative == "Cargo.lock":
                    path.write_text(path.read_text().replace('checksum = "', 'checksum = "wrong'))
                else:
                    path.write_bytes(path.read_bytes() + b"changed\n")
                with self.assertRaises(ValueError):
                    PACKAGE.package_dependency_notices(metadata, base / "output", root_packages=("hypercore_schema",))
                self.assertFalse((base / "output").exists())


    def test_case_insensitive_license_and_attribution_keep_original_names(self):
        for filename in ("license-mit", "LiCeNcE.txt", "cOpYiNg"):
            with self.subTest(filename=filename), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary) / "source"
                root.mkdir()
                files = {filename: b"actual license\n", "nOtIcE": b"actual NOTICE\n",
                         "Copyright.txt": b"actual copyright attribution\n"}
                for name, content in files.items():
                    (root / name).write_bytes(content)
                output = Path(temporary) / "output"
                PACKAGE.package_dependency_notices(self.metadata(root), output)
                row, = json.loads((output / "share/dependency-notices.json").read_text())
                self.assertEqual({Path(item["path"]).name[3:]: (output / item["path"]).read_bytes()
                                  for item in row["files"]}, files)

    def test_unmapped_import_cannot_inherit_lowercase_repository_license(self):
        with tempfile.TemporaryDirectory() as temporary:
            repository = Path(temporary) / "repository"
            source = repository / "crates/owned"
            source.mkdir(parents=True)
            (repository / "license-mit").write_bytes(b"actual workspace license")
            with mock.patch.object(PACKAGE, "ROOT", repository):
                output = Path(temporary) / "output"
                with self.assertRaisesRegex(ValueError, "No actual license file"):
                    PACKAGE.package_dependency_notices(self.metadata(source), output)
            self.assertFalse(output.exists())

    def test_attribution_alone_or_license_directory_does_not_supply_license(self):
        with tempfile.TemporaryDirectory() as temporary:
            source = Path(temporary) / "unlicensed"
            source.mkdir()
            (source / "Copyright.txt").write_text("attribution only")
            (source / "notice").write_text("notice only")
            (source / "license-directory").mkdir()
            with self.assertRaisesRegex(ValueError, "No actual license file"):
                PACKAGE.package_dependency_notices(self.metadata(source), Path(temporary) / "output")

    def test_case_insensitive_license_symlink_remains_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            source = Path(temporary) / "source"
            source.mkdir()
            target = Path(temporary) / "external"
            target.write_text("external license")
            (source / "license-mit").symlink_to(target)
            with self.assertRaisesRegex(ValueError, "regular non-symlink"):
                PACKAGE.package_dependency_notices(self.metadata(source), Path(temporary) / "output")

    def test_exact_winapi_restores_both_upstream_licenses_and_published_attribution(self):
        with self.declared_supplement_fixture("winapi-x86_64-pc-windows-gnu", "0.4.0") as (base, package, metadata, expected, observed):
            source = Path(package["manifest_path"]).parent
            (source / "notice").write_bytes(b"actual leaf notice\n")
            output = base / "output"
            PACKAGE.package_dependency_notices(metadata, output, root_packages=(package["name"],))
            row, = json.loads((output / "share/dependency-notices.json").read_text())
            self.assertEqual(row["license_expression"], "MIT/Apache-2.0")
            self.assertNotIn("selected_distribution_license", row)
            self.assertEqual(row["license_provenance"]["authors_declared"], ["Peter Atashian <retep998@gmail.com>"])
            files = {Path(item["path"]).name[3:]: (output / item["path"]).read_bytes() for item in row["files"]}
            for filename in ("LICENSE-MIT", "LICENSE-APACHE"):
                self.assertEqual(files[filename], (ROOT / "third_party/winapi-x86_64-pc-windows-gnu-0.4.0" / filename).read_bytes())
            for filename in ("Cargo.toml.orig", "build.rs", "src/lib.rs"):
                self.assertEqual(files[Path(filename).name], (source / filename).read_bytes())
            self.assertEqual(files["notice"], b"actual leaf notice\n")
            for path in expected:
                observed.assert_any_call(path)
            self.assertNotIn(str(base), json.dumps(row))

    def test_winapi_supplement_rejects_identity_lock_source_and_license_changes(self):
        changes = ("version", "source", "license", "repository", "authors", "checksum", "duplicate-record",
                   "Cargo.toml", "Cargo.toml.orig", "build.rs", "src/lib.rs", "LICENSE-MIT", "LICENSE-APACHE")
        for change in changes:
            with self.subTest(change=change), self.declared_supplement_fixture("winapi-x86_64-pc-windows-gnu", "0.4.0") as (base, package, metadata, expected, _):
                source = Path(package["manifest_path"]).parent
                if change in ("version", "source", "license", "repository", "authors"):
                    package[change] = ["wrong"] if change == "authors" else "wrong"
                elif change in ("checksum", "duplicate-record"):
                    lock = base / "repository/Cargo.lock"
                    text = lock.read_text()
                    lock.write_text(text.replace('checksum = "', 'checksum = "wrong') if change == "checksum" else text + text[text.index("[[package]]"):])
                elif change in ("LICENSE-MIT", "LICENSE-APACHE"):
                    path = base / "repository/third_party/winapi-x86_64-pc-windows-gnu-0.4.0" / change
                    path.write_bytes(path.read_bytes() + b"changed")
                else:
                    expected[source / change] = "0" * 64
                with self.assertRaises(ValueError):
                    PACKAGE.package_dependency_notices(metadata, base / "output", root_packages=(package["name"],))
                self.assertFalse((base / "output").exists())


class HelperComponentPackagingTests(unittest.TestCase):
    @staticmethod
    def elf_bytes(machine, kind=3):
        # Inert test data: only the ELF header fields checked during packaging, no code.
        ident = b"\x7fELF\x02\x01\x01".ljust(16, b"\0")
        return struct.pack("<16sHHIQQQIHHHHHH", ident, kind, machine, 1, 0, 0, 0, 0,
                           64, 0, 0, 0, 0, 0) + b"fixture payload"

    @contextlib.contextmanager
    def fixture(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            repository = base / "repository"
            source = repository / "packaging/linux"
            source.mkdir(parents=True)
            for name in (*PACKAGE.POLICIES, "install-vpn-helper.py", "vpn-helper.example.json", "README.md"):
                (source / name).write_text("synthetic " + name)
            for name in ("LICENSE", "NOTICE", "THIRD_PARTY_LICENSES.md", "Cargo.lock"):
                (repository / name).write_text("synthetic " + name)
            target = base / "target"
            binaries = target / "x86_64-unknown-linux-gnu/release"
            binaries.mkdir(parents=True)
            (binaries / "centeral-vpn-helper").write_bytes(self.elf_bytes(62))
            package_dirs = {"vpn": repository / "crates/centeral-vpn", "sdk": repository / "crates/centeral-sdk",
                            "desktop": repository, "sync": base / "unlicensed-sync"}
            for path in package_dirs.values():
                path.mkdir(parents=True, exist_ok=True)
            names = {"vpn": "centeral-vpn", "sdk": "centeral-sdk", "desktop": "centeral", "sync": "centeralsync-core"}
            def dep(name):
                return {"name": name, "optional": False, "kind": None, "target": None}
            packages = [{"id": key, "name": names[key], "version": "0.1", "source": None,
                         "license": "GPL-3.0-only" if key == "sync" else "MIT", "manifest_path": str(path / "Cargo.toml"),
                         "dependencies": [dep("centeral-sdk")] if key == "vpn" else [dep("centeralsync-core")] if key == "desktop" else [],
                         "features": {"linux-backend": ["linux-exit-node"], "linux-exit-node": []} if key == "vpn" else {}}
                        for key, path in package_dirs.items()]
            nodes = [{"id": key, "features": ["linux-backend", "linux-exit-node"] if key == "vpn" else [],
                      "deps": [{"name": names[child].replace("-", "_"), "pkg": child,
                                "dep_kinds": [{"kind": None, "target": None}]} for child in
                               (["sdk"] if key == "vpn" else ["sync"] if key == "desktop" else [])]}
                     for key in package_dirs]
            metadata = {"packages": packages, "resolve": {"nodes": nodes}, "target_directory": str(target)}
            calls = []
            def cargo(arguments, env, *, capture=False):
                calls.append(arguments)
                return SimpleNamespace(stdout=json.dumps(metadata) if capture else "")
            with mock.patch.object(PACKAGE, "ROOT", repository), mock.patch.object(PACKAGE, "cargo", side_effect=cargo), \
                    mock.patch.object(PACKAGE.platform, "system", return_value="Linux"), \
                    mock.patch.object(INSTALL.platform, "machine", return_value="x86_64"):
                yield base, metadata, calls

    def build(self, base):
        output = base / "output"
        PACKAGE.build_bundle(output, "x86_64", 1, False, "vpn-helper")
        return output, json.loads((output / "manifest.json").read_text())

    def write_manifest(self, output, manifest):
        (output / "manifest.json").write_text(json.dumps(manifest))

    def update_index(self, output, manifest, rows):
        path = output / "share/dependency-notices.json"
        path.write_text(json.dumps(rows))
        manifest["files"]["share/dependency-notices.json"].update(bytes=path.stat().st_size, sha256=INSTALL.sha(path))
        self.write_manifest(output, manifest)

    def test_helper_component_builds_only_helper_and_collects_actual_root_not_desktop(self):
        with self.fixture() as (base, _, calls):
            output, manifest = self.build(base)
            self.assertEqual(len(calls), 2)
            self.assertEqual(calls[0], ["build", "--release", "--locked", "--target", "x86_64-unknown-linux-gnu", "--jobs", "1",
                                      "-p", "centeral-vpn", "--no-default-features", "--features", "linux-backend", "--bin", "centeral-vpn-helper"])
            self.assertEqual(calls[1][-4:], ["--manifest-path", str(base / "repository/crates/centeral-vpn/Cargo.toml"), "--features", "linux-backend"])
            self.assertIn("--no-default-features", calls[1])
            self.assertEqual(manifest["format"], "centeral.linux-vpn-helper.v1")
            self.assertEqual(manifest["component"], "vpn-helper")
            self.assertFalse((output / "bin").exists())
            self.assertFalse((output / "INCOMPLETE").exists())
            index = json.loads((output / "share/dependency-notices.json").read_text())
            self.assertEqual({row["name"] for row in index}, {"centeral-vpn", "centeral-sdk"})
            desired, accepted = INSTALL.package_files(output)
            self.assertEqual(set(desired), {str(value[0]) for value in INSTALL.FILES.values()})
            self.assertEqual(accepted, manifest)
            self.assertEqual(manifest["vpn_helper_capabilities"], ["device_name_aliases_v1"])
            projection = json.loads(INSTALL.projection_content(desired, manifest))
            self.assertEqual(projection, {"format": INSTALL.CAPABILITY_FORMAT,
                "helper_sha256": manifest["files"]["libexec/centeral-vpn-helper"]["sha256"],
                "capabilities": ["device_name_aliases_v1"]})
            for row in index:
                for notice in row["files"]:
                    self.assertEqual(INSTALL.sha(output / notice["path"]), notice["sha256"])

    def test_helper_component_is_complete_under_restrictive_umask(self):
        previous = os.umask(0o077)
        try:
            with self.fixture() as (base, _, _):
                output, manifest = self.build(base)
                index = output / "share/dependency-notices.json"
                self.assertEqual(stat.S_IMODE(index.stat().st_mode), 0o644)
                self.assertEqual(manifest["files"]["share/dependency-notices.json"]["mode"], 0o644)
                desired, accepted = INSTALL.package_files(output)
                self.assertEqual(accepted, manifest)
                self.assertEqual(set(desired), {str(value[0]) for value in INSTALL.FILES.values()})
        finally:
            os.umask(previous)

    def test_unqualified_legacy_bundle_stops_before_build(self):
        with self.fixture() as (base, _, calls):
            with self.assertRaisesRegex(ValueError, "Historical Iced full bundle unavailable"):
                PACKAGE.build_bundle(base / "full", "x86_64", 1, False)
            self.assertFalse(calls)
            self.assertFalse((base / "full").exists())

    @mock.patch.object(PACKAGE, "require_legacy_desktop", lambda: None)
    def test_full_package_refuses_other_arch_in_each_target_named_release_slot(self):
        names = ("mysync", "centeral-tui", "centeral-vpn-helper")
        for arch, machine, other in (("x86_64", 62, 183), ("aarch64", 183, 62)):
            target = f"{arch}-unknown-linux-gnu"
            for wrong in names:
                with self.subTest(target=target, wrong=wrong), self.fixture() as (base, metadata, _):
                    directory = Path(metadata["target_directory"]) / target / "release"
                    directory.mkdir(parents=True, exist_ok=True)
                    for name in names:
                        (directory / name).write_bytes(self.elf_bytes(other if name == wrong else machine))
                    output = base / "full"
                    with self.assertRaisesRegex(ValueError, f"^{wrong}: expected a {target} executable ELF"):
                        PACKAGE.build_bundle(output, arch, 1, True)
                    self.assertTrue((output / "INCOMPLETE").is_file())
                    self.assertFalse((output / "manifest.json").exists())
                    self.assertFalse((base / "full.tar.gz").exists())

    def test_target_copy_preserves_header_and_remaining_bytes_for_both_executable_types(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for target, machine in (("x86_64-unknown-linux-gnu", 62), ("aarch64-unknown-linux-gnu", 183)):
                for kind in (2, 3):
                    with self.subTest(target=target, kind=kind):
                        data = self.elf_bytes(machine, kind)
                        src = root / "source"
                        dst = root / f"{target}-{kind}"
                        src.write_bytes(data)
                        PACKAGE.copy(src, dst, 0o755, elf_target=target)
                        self.assertEqual(dst.read_bytes(), data)
                        self.assertEqual(stat.S_IMODE(dst.stat().st_mode), 0o755)

    @mock.patch.object(PACKAGE, "require_legacy_desktop", lambda: None)
    def test_default_full_mode_keeps_three_graphs_and_desktop_metadata(self):
        with self.fixture() as (base, _, calls):
            # Stop at metadata before any payload creation; no real Cargo is invoked.
            def record(arguments, env, *, capture=False):
                calls.append(arguments)
                if capture:
                    raise RuntimeError("stop after graph selection")
                return SimpleNamespace(stdout="")
            with mock.patch.object(PACKAGE, "cargo", side_effect=record), self.assertRaisesRegex(RuntimeError, "graph selection"):
                PACKAGE.build_bundle(base / "full", "x86_64", 1, False)
            self.assertEqual([c[c.index("--bin") + 1] for c in calls[:3]], ["mysync", "centeral-tui", "centeral-vpn-helper"])
            self.assertEqual(calls[3][-1], "centeral/desktop,centeral/tui,centeral/linux-vpn,centeral-vpn/linux-backend")
            self.assertFalse((base / "full").exists())

    def test_missing_helper_dependency_license_preserves_incomplete_failure(self):
        with self.fixture() as (base, metadata, _):
            unlicensed = base / "unlicensed-helper-dependency"
            unlicensed.mkdir()
            next(row for row in metadata["packages"] if row["id"] == "sdk")["manifest_path"] = str(unlicensed / "Cargo.toml")
            with self.assertRaisesRegex(ValueError, "No actual license file"):
                self.build(base)
            self.assertTrue((base / "output/INCOMPLETE").exists())
            self.assertFalse((base / "output/manifest.json").exists())
            with self.assertRaisesRegex(ValueError, "incomplete"):
                INSTALL.package_files(base / "output")

    def test_full_manifest_input_remains_supported_and_incomplete_rejects_both(self):
        with self.fixture() as (base, _, _):
            output, component = self.build(base)
            full = {key: value for key, value in component.items() if key not in ("component", "build_features", "notice_roots")}
            full["format"] = "centeral.linux-release.v1"
            self.write_manifest(output, full)
            self.assertEqual(INSTALL.package_files(output)[1], full)
            for manifest in (full, component):
                self.write_manifest(output, manifest)
                (output / "INCOMPLETE").write_text("unfinished")
                with self.assertRaisesRegex(ValueError, "incomplete"):
                    INSTALL.package_files(output)
                (output / "INCOMPLETE").unlink()

    def test_component_identity_and_target_mismatches_are_rejected(self):
        with self.fixture() as (base, _, _):
            output, original = self.build(base)
            for key, value in (("format", "unknown"), ("format", "centeral.linux-release.v1"), ("component", "full"),
                               ("build_features", []), ("notice_roots", ["centeral"]), ("profile", "debug"),
                               ("cargo_lock_sha256", "bad"), ("target", "aarch64-unknown-linux-gnu")):
                with self.subTest(key=key, value=value):
                    self.write_manifest(output, {**original, key: value})
                    with self.assertRaises(ValueError):
                        INSTALL.package_files(output)

    def test_required_files_destinations_and_payload_records_are_not_optional(self):
        with self.fixture() as (base, _, _):
            output, original = self.build(base)
            for name in ("polkit/com.smallthingz.centeral.vpn.policy", "share/LICENSE", "share/dependency-notices.json"):
                changed = copy.deepcopy(original); del changed["files"][name]
                self.write_manifest(output, changed)
                with self.subTest(missing=name), self.assertRaises(ValueError):
                    INSTALL.package_files(output)
            changed = copy.deepcopy(original); changed["vpn_helper"]["libexec/centeral-vpn-helper"]["destination"] = "/tmp/other"
            self.write_manifest(output, changed)
            with self.assertRaisesRegex(ValueError, "fixed install destination"):
                INSTALL.package_files(output)
            for key, value in (("sha256", "0" * 64), ("bytes", 1), ("mode", 0o4755)):
                changed = copy.deepcopy(original); changed["files"]["libexec/centeral-vpn-helper"][key] = value
                self.write_manifest(output, changed)
                with self.subTest(field=key), self.assertRaises(ValueError):
                    INSTALL.package_files(output)

    def test_notice_tampering_and_referenced_inventory_mismatch_reject(self):
        with self.fixture() as (base, _, _):
            output, original = self.build(base)
            index = json.loads((output / "share/dependency-notices.json").read_text())
            notice = output / index[0]["files"][0]["path"]
            saved = notice.read_bytes(); notice.write_bytes(saved + b"changed")
            with self.assertRaises(ValueError):
                INSTALL.package_files(output)
            notice.write_bytes(saved)
            for kind in ("missing-root", "duplicate-root", "wrong-reference", "empty-files"):
                rows = copy.deepcopy(index)
                if kind == "missing-root": rows = [row for row in rows if row["name"] != "centeral-vpn"]
                elif kind == "duplicate-root": rows.append(next(row for row in rows if row["name"] == "centeral-vpn"))
                elif kind == "wrong-reference": rows[0]["files"][0]["sha256"] = "0" * 64
                else: rows[0]["files"] = []
                changed = copy.deepcopy(original); self.update_index(output, changed, rows)
                with self.subTest(kind=kind), self.assertRaises(ValueError):
                    INSTALL.package_files(output)

    def test_component_paths_modes_and_notice_symlinks_reject(self):
        with self.fixture() as (base, _, _):
            output, original = self.build(base)
            changed = copy.deepcopy(original)
            changed["files"]["../outside"] = next(iter(changed["files"].values()))
            self.write_manifest(output, changed)
            with self.assertRaises(ValueError): INSTALL.package_files(output)
            self.write_manifest(output, original)
            helper = output / "libexec/centeral-vpn-helper"
            helper.chmod(0o4755)
            with self.assertRaises(ValueError): INSTALL.package_files(output)
            helper.chmod(0o755)
            index = json.loads((output / "share/dependency-notices.json").read_text())
            notice = output / index[0]["files"][0]["path"]
            other = base / "outside-license"; other.write_bytes(notice.read_bytes())
            notice.unlink(); notice.symlink_to(other)
            with self.assertRaises(ValueError): INSTALL.package_files(output)

    def test_unknown_component_never_starts_build_or_creates_output(self):
        with self.fixture() as (base, _, calls), self.assertRaisesRegex(ValueError, "Unknown Linux package component"):
            PACKAGE.build_bundle(base / "unknown", "x86_64", 1, False, "other")
        self.assertEqual(calls, [])


class OptionalHelperCapabilityTests(unittest.TestCase):
    def desired(self):
        return {str(INSTALL.FILES["libexec/centeral-vpn-helper"][0]): {"sha256": "12" * 32, "mode": 0o755}}

    def test_absent_legacy_and_unknown_capability_keep_canonical_only(self):
        old = {"format": INSTALL.FORMAT, "phase": "installed", "owned": self.desired()}
        before = copy.deepcopy(old)
        self.assertIsNone(INSTALL.validate_projection(old))
        INSTALL.validate_entries(old["owned"])
        for manifest in ({}, {"vpn_helper_capabilities": ["future"]}, {"vpn_helper_capabilities": "device_name_aliases_v1"}):
            content = json.loads(INSTALL.projection_content(self.desired(), manifest))
            self.assertEqual(content["capabilities"], [])
            self.assertEqual(content["helper_sha256"], "12" * 32)
        self.assertEqual(old, before)

    def test_projection_intent_is_separate_and_unowned_sidecar_is_never_adopted(self):
        with tempfile.TemporaryDirectory() as temporary, mock.patch.object(INSTALL, "CAPABILITY_PATH", Path(temporary) / "capabilities.json"):
            content = INSTALL.projection_content(self.desired(), {"vpn_helper_capabilities": ["device_name_aliases_v1"]})
            old = {"format": INSTALL.FORMAT, "phase": "installed", "owned": self.desired()}
            intent = INSTALL.prepare_projection(old, content)
            self.assertIsNone(intent["owned"])
            self.assertEqual(intent["pending"]["mode"], 0o644)
            INSTALL.CAPABILITY_PATH.write_bytes(content)
            original = INSTALL.CAPABILITY_PATH.read_bytes()
            # Matching bytes alone do not confer ownership after an old installer
            # has discarded the optional field or another owner created this file.
            self.assertIsNone(INSTALL.prepare_projection(old, content))
            self.assertEqual(INSTALL.CAPABILITY_PATH.read_bytes(), original)
            with mock.patch.object(INSTALL, "trusted_file"):
                pending = {**old, "capability_projection": intent}
                self.assertEqual(INSTALL.prepare_projection(pending, content), intent)
                INSTALL.CAPABILITY_PATH.write_bytes(b"changed original sidecar")
                with self.assertRaisesRegex(ValueError, "changed"):
                    INSTALL.prepare_projection(pending, content)
                self.assertEqual(INSTALL.CAPABILITY_PATH.read_bytes(), b"changed original sidecar")
            self.assertNotIn("capability_projection", old)

    def test_owned_projection_replacement_retains_old_and_new_exact_hashes(self):
        with tempfile.TemporaryDirectory() as temporary, mock.patch.object(INSTALL, "CAPABILITY_PATH", Path(temporary) / "capabilities.json"), mock.patch.object(INSTALL, "trusted_file"):
            first = INSTALL.projection_content(self.desired(), {"vpn_helper_capabilities": ["device_name_aliases_v1"]})
            intent = INSTALL.prepare_projection({}, first)
            INSTALL.CAPABILITY_PATH.write_bytes(first)
            saved = {"owned": intent["pending"], "pending": None}
            changed = self.desired()
            changed[next(iter(changed))]["sha256"] = "34" * 32
            second = INSTALL.projection_content(changed, {"vpn_helper_capabilities": ["device_name_aliases_v1"]})
            next_intent = INSTALL.prepare_projection({"capability_projection": saved}, second)
            self.assertEqual(next_intent["owned"], saved["owned"])
            self.assertNotEqual(next_intent["pending"], saved["owned"])
            self.assertTrue(INSTALL.confirm_projection(next_intent))
            INSTALL.CAPABILITY_PATH.write_bytes(second)
            self.assertTrue(INSTALL.confirm_projection(next_intent))
            with self.assertRaisesRegex(ValueError, "pending"):
                INSTALL.prepare_projection({"capability_projection": next_intent}, first)
            self.assertEqual(INSTALL.CAPABILITY_PATH.read_bytes(), second)


    def test_actual_temp_install_and_uninstall_preserve_unowned_and_changed_projection(self):
        with tempfile.TemporaryDirectory() as temporary, contextlib.ExitStack() as patches:
            root = Path(temporary)
            package = root / "package"
            (package / "libexec").mkdir(parents=True)
            source = package / "libexec/centeral-vpn-helper"
            source.write_bytes(b"owned synthetic helper first")
            installed = root / "installed-helper"
            projection_path = root / "capabilities.json"
            receipt = root / "receipt.json"
            files = {"libexec/centeral-vpn-helper": (installed, 0o755)}
            manifest = {"target": "owned-test-target", "cargo_lock_sha256": "56" * 32,
                        "vpn_helper_capabilities": ["device_name_aliases_v1"]}
            def package_files(_):
                return {str(installed): {"sha256": INSTALL.sha(source), "mode": 0o755}}, manifest
            for name, value in (("FILES", files), ("STATE", receipt), ("CONFIG", root / "config.json"),
                                ("CAPABILITY_PATH", projection_path)):
                patches.enter_context(mock.patch.object(INSTALL, name, value))
            patches.enter_context(mock.patch.object(INSTALL, "package_files", side_effect=package_files))
            patches.enter_context(mock.patch.object(INSTALL, "allocator_lock", return_value=contextlib.nullcontext()))
            patches.enter_context(mock.patch.object(INSTALL, "trusted_directory"))
            patches.enter_context(mock.patch.object(INSTALL, "trusted_file"))
            patches.enter_context(mock.patch.object(INSTALL.os, "fchown"))
            # Exercise the actual atomic receipt/file ordering on owned temp files.
            # No installed path, helper process, allocator or privilege is accessed.
            INSTALL.install(package)
            first = INSTALL.load_state()
            self.assertEqual(first["phase"], "installed")
            self.assertEqual(set(first["owned"]), {str(installed)})
            self.assertIsNone(first["capability_projection"]["pending"])
            self.assertEqual(stat.S_IMODE(receipt.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(projection_path.stat().st_mode), 0o644)
            source.write_bytes(b"owned synthetic helper replacement")
            INSTALL.install(package)
            current = projection_path.read_bytes()
            self.assertEqual(json.loads(current)["helper_sha256"], INSTALL.sha(installed))
            before_receipt = receipt.read_bytes()
            projection_path.write_bytes(b"changed capability bytes")
            with self.assertRaisesRegex(ValueError, "changed"):
                INSTALL.uninstall()
            self.assertEqual(receipt.read_bytes(), before_receipt)
            self.assertEqual(installed.read_bytes(), source.read_bytes())
            self.assertEqual(projection_path.read_bytes(), b"changed capability bytes")
            projection_path.write_bytes(current)
            INSTALL.uninstall()
            self.assertFalse(installed.exists())
            self.assertFalse(projection_path.exists())
            self.assertEqual(INSTALL.load_state()["phase"], "removed")
            # An older installer accepts the receipt but may discard its optional
            # top-level field. Even matching leftover bytes must not be adopted.
            INSTALL.install(package)
            legacy = INSTALL.load_state()
            legacy.pop("capability_projection")
            INSTALL.write_state(legacy)
            unowned = projection_path.read_bytes()
            INSTALL.install(package)
            self.assertNotIn("capability_projection", INSTALL.load_state())
            self.assertEqual(projection_path.read_bytes(), unowned)
            INSTALL.uninstall()
            self.assertFalse(installed.exists())
            self.assertEqual(projection_path.read_bytes(), unowned)


class ConfigurationTests(unittest.TestCase):
    def test_exit_journal_versions_preserve_historical_nonce_separation(self):
        self.assertTrue(INSTALL.valid_exit_journal_version({"version": 1}))
        self.assertTrue(INSTALL.valid_exit_journal_version({"version": 2, "request_nonce": list(range(16))}))
        self.assertFalse(INSTALL.valid_exit_journal_version({"version": 1, "request_nonce": [1] * 16}))

    def test_new_exit_journal_requires_exact_byte_nonce_and_integer_version(self):
        for nonce in (None, [], [1] * 15, [1] * 17, [True] * 16, [256] * 16, [-1] * 16, "0" * 32):
            with self.subTest(nonce=nonce):
                self.assertFalse(INSTALL.valid_exit_journal_version({"version": 2, "request_nonce": nonce}))
        for version in (True, False, 0, 3, "2", 2.0):
            with self.subTest(version=version):
                self.assertFalse(INSTALL.valid_exit_journal_version({"version": version, "request_nonce": [1] * 16}))

    def test_schema_matches_helper_and_does_not_accept_public_or_unaligned_pool(self):
        good = {"pool_base": "100.112.0.0", "pool_prefix": 24, "max_lease_seconds": 3600}
        self.assertEqual(INSTALL.validate_configuration(good), good)
        for patch in ({"pool_base": "8.8.8.0"}, {"pool_base": "100.112.0.1"},
                      {"pool_base": 1685069824}, {"pool_prefix": True},
                      {"max_lease_seconds": 86401}, {"enable_forwarding": True}):
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                INSTALL.validate_configuration({**good, **patch})

    def test_optional_ipv6_pool_is_bounded_aligned_and_cannot_change_forwarding(self):
        base = {"pool_base": "100.112.0.0", "pool_prefix": 24, "max_lease_seconds": 3600}
        self.assertEqual(INSTALL.validate_configuration(base), base)
        self.assertEqual(INSTALL.validate_configuration({**base, "ipv6_pool": None})["ipv6_pool"], None)
        for pool in ({"base": "fd12:3456::", "prefix": 120}, {"base": "fd12:3456::", "prefix": 126}):
            self.assertEqual(INSTALL.validate_configuration({**base, "ipv6_pool": pool})["ipv6_pool"], pool)
        for pool in ({"base": "2001:4860::", "prefix": 126}, {"base": "fd12::1", "prefix": 126},
                     {"base": "fd12::", "prefix": 119}, {"base": "fd12::", "prefix": 127},
                     {"base": "fd12::", "prefix": True}, {"base": 1, "prefix": 126},
                     {"base": "fd12::", "prefix": 126, "enable_forwarding": True}):
            with self.subTest(pool=pool), self.assertRaises(ValueError):
                INSTALL.validate_configuration({**base, "ipv6_pool": pool})

    def test_dual_stack_journal_requires_exact_version_and_ula_pair(self):
        pair = {"host": "fd12::1", "client": "fd12::2"}
        good = {"version": 3, "request_nonce": list(range(16)), "ipv6": pair}
        self.assertTrue(INSTALL.valid_exit_journal_version(good))
        for change in ({"version": 2}, {"version": 1}, {"ipv6": None},
                       {"ipv6": {"host": "fd12::1", "client": "fd12::3"}},
                       {"ipv6": {"host": "2001:4860::1", "client": "2001:4860::2"}},
                       {"request_nonce": None}):
            with self.subTest(change=change):
                self.assertFalse(INSTALL.valid_exit_journal_version({**good, **change}))

    def test_receipt_cannot_select_unrelated_path_or_setuid_mode(self):
        target = "/usr/libexec/centeral-vpn-helper"
        good = {target: {"sha256": "a" * 64, "mode": 0o755}}
        self.assertEqual(INSTALL.validate_entries(good), good)
        with self.assertRaises(ValueError):
            INSTALL.validate_entries({"/etc/another-app.conf": good[target]})
        with self.assertRaises(ValueError):
            INSTALL.validate_entries({target: {"sha256": "a" * 64, "mode": 0o4755}})


class PreservationTests(unittest.TestCase):
    def test_config_publication_never_overwrites_an_existing_file(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            config = directory / "existing.json"
            config.write_bytes(b"administrator-owned bytes\n")
            source = directory / "reviewed.json"
            source.write_text(json.dumps({"pool_base": "100.112.0.0", "pool_prefix": 24, "max_lease_seconds": 3600}))
            with mock.patch.object(INSTALL, "CONFIG", config), mock.patch.object(INSTALL, "allocator_lock", return_value=contextlib.nullcontext()), mock.patch.object(INSTALL, "trusted_directory"), mock.patch.object(INSTALL.os, "fchown"), self.assertRaises(FileExistsError):
                INSTALL.init_config(source)
            self.assertEqual(config.read_bytes(), b"administrator-owned bytes\n")
            self.assertEqual(sorted(path.name for path in directory.iterdir()), ["existing.json", "reviewed.json"])

    def test_config_fsync_failure_does_not_publish_partial_configuration(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            config = directory / "absent.json"
            source = directory / "reviewed.json"
            source.write_text(json.dumps({"pool_base": "100.112.0.0", "pool_prefix": 24, "max_lease_seconds": 3600}))
            with mock.patch.object(INSTALL, "CONFIG", config), mock.patch.object(INSTALL, "allocator_lock", return_value=contextlib.nullcontext()), mock.patch.object(INSTALL, "trusted_directory"), mock.patch.object(INSTALL.os, "fchown"), mock.patch.object(INSTALL.os, "fsync", side_effect=OSError("simulated write barrier failure")), self.assertRaises(OSError):
                INSTALL.init_config(source)
            self.assertFalse(config.exists())
            self.assertEqual([path.name for path in directory.iterdir()], ["reviewed.json"])

    def test_changed_installed_content_is_rejected_and_preserved(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "owned-helper"
            path.write_bytes(b"original")
            path.chmod(0o755)
            receipt = {str(path): {"sha256": INSTALL.sha(path), "mode": 0o755}}
            path.write_bytes(b"administrator replacement")
            # Isolate the ownership predicate; no root path or privileged installer is invoked.
            with mock.patch.object(INSTALL, "trusted_file"), self.assertRaises(ValueError):
                INSTALL.confirm_current(receipt)
            self.assertEqual(path.read_bytes(), b"administrator replacement")

    def test_partial_install_accepts_only_original_or_selected_pending_bytes(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "owned-policy"
            path.write_bytes(b"old")
            path.chmod(0o644)
            original = {str(path): {"sha256": INSTALL.sha(path), "mode": 0o644}}
            path.write_bytes(b"new")
            pending = {str(path): {"sha256": INSTALL.sha(path), "mode": 0o644}}
            with mock.patch.object(INSTALL, "trusted_file"):
                INSTALL.confirm_current(original, pending)
                path.write_bytes(b"third version")
                with self.assertRaises(ValueError):
                    INSTALL.confirm_current(original, pending)
            self.assertEqual(path.read_bytes(), b"third version")

    def test_missing_file_is_only_tolerated_by_explicit_partial_removal_mode(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "absent-owned-policy"
            receipt = {str(path): {"sha256": "b" * 64, "mode": 0o644}}
            with self.assertRaises(ValueError):
                INSTALL.confirm_current(receipt)
            INSTALL.confirm_current(receipt, missing=True)
            self.assertFalse(path.exists())


if __name__ == "__main__":
    unittest.main()
