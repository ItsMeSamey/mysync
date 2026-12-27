"""Android QA UI against an isolated real Linux provider. Use empty QA apps."""
import argparse
import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile
import time
import xml.etree.ElementTree as ET

from pair import Host, log, wait_for

ACCOUNT = "com.smallthingz.centeral.syncqa"
VAULT = "dev.mypass.syncqa"
PASSWORD = "test%sfixture%sonly"
ITEM = "Pair test\nfixture\nexample.test"


class Phone:
    def __init__(self, serial):
        self.adb = ["adb", "-s", serial, "shell"]

    def run(self, *args):
        return subprocess.check_output(self.adb + list(args), timeout=30).decode()

    def start(self, package):
        self.package = package
        activity = "dev.mypass.MainActivity" if package == VAULT else ".MainActivity"
        self.run("am", "start", "-W", "-n", package + "/" + activity)
        time.sleep(1)

    def check(self):
        if not any("mCurrentFocus=" in line and self.package + "/" in line
                   for line in self.run("dumpsys", "window").splitlines()):
            raise RuntimeError("QA app lost focus")

    def nodes(self):
        self.check()
        path = "/data/local/tmp/qa-" + os.urandom(12).hex() + ".xml"
        raw = self.run(f"umask 077; uiautomator dump {path} >/dev/null && cat {path}; rm -f {path}")
        return [n for n in ET.fromstring(raw).iter("node") if n.get("package") == self.package]

    def find(self, label):
        def lookup():
            return next((n.attrib for n in self.nodes()
                         if label in (n.get("text"), n.get("content-desc"))), None)
        return wait_for(label, lookup, 45)

    def tap(self, node):
        self.check()
        x, y, r, b = map(int, re.findall(r"\d+", node["bounds"]))
        self.run("input", "tap", str((x+r)//2), str((y+b)//2))
        time.sleep(.5)

    def click(self, label):
        self.tap(self.find(label))

    def enter(self, value):
        self.check()
        # Only synthetic fixtures. Keep ephemeral invites out of test logs.
        result = subprocess.run(self.adb + ["input text " + shlex.quote(value)],
                                stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        if result.returncode:
            raise RuntimeError("QA input failed")

    def secret(self, index=0):
        fields = [n.attrib for n in self.nodes() if n.get("password") == "true"]
        return fields[index]

    def sync(self, account):
        self.tap(self.secret())
        self.enter(PASSWORD)
        self.click("Sync passwords via Centeral")
        if not any(n.get("text") == account for n in self.nodes()):
            raise RuntimeError("Unexpected sync account")
        self.click("Confirm sync")
        self.find("Sync finished on this device.")

    def receive(self, account, deleted=False):
        # The local commit can precede replication. Reopen between rounds.
        for attempt in range(4):
            self.sync(account)
            self.unlock()
            self.find("Trash")
            rows = self.nodes()
            if any(n.get("text") == ITEM for n in rows) != deleted:
                return
            self.click("Lock")
            log("Waiting for peer replication")
            time.sleep(8)
        raise TimeoutError("replication")

    def unlock(self):
        self.tap(self.secret())
        self.enter(PASSWORD)
        self.click("Unlock vault")


def test(phone, pc):
    phone.start(VAULT)
    phone.find("Create vault")
    if phone.secret()["focused"] != "true":
        raise RuntimeError("First password field must have focus")
    phone.enter(PASSWORD)
    phone.tap(phone.secret(1))
    phone.enter(PASSWORD)
    phone.click("Create vault")
    phone.click("Lock")
    phone.find("Unlock vault")
    log("PASS direct creation and lock")
    phone.start(ACCOUNT)
    phone.click("Join account")
    field = phone.secret()
    model = phone.run("getprop", "ro.product.model").strip()
    pc.account("create")
    pc.vault("create")
    pc.vault("add")
    with pc.provider() as state:
        account = state["account"]
        pc.sync(account)
        invite = pc.account("invite", owner=state["owner"])["payload"]
        phone.tap(field)
        phone.enter(invite)
        phone.click("Join")
        def review():
            current = pc.account()
            reviews = current["requests"]
            if not reviews:
                return None
            if len(reviews) != 1 or reviews[0]["name"] != model or current["account"] != account:
                raise RuntimeError("Unexpected pairing request")
            return current
        request = wait_for("pairing", review, 120)
        pc.account("accept", owner=request["owner"], id=request["requests"][0]["id"])
        phone.find("Linked devices")
        wait_for("roster", lambda: len(pc.account()["devices"]) == 2)
        log("PASS paired")
        phone.start(VAULT)
        phone.receive(account)
        phone.click(ITEM)
        log("PASS login received")
        phone.click("Edit login")
        phone.tap(phone.secret())
        phone.enter("second")
        phone.click("Save")
        phone.click("Lock")
        phone.sync(account)
        pc.receive(account, "second")
        log("PASS mobile edit received on Linux")
        phone.start(ACCOUNT)
        phone.click("Account details")
        phone.click("Stop sync")
        phone.find("Start sync")
        pc.vault("delete")
        pc.sync(account)
        phone.click("Start sync")
        phone.find("Linked devices")
        time.sleep(10)
        phone.start(VAULT)
        phone.receive(account, deleted=True)
        phone.find("No logins yet")
        phone.click("Trash")
        phone.find(ITEM)
        phone.click("Lock")
        log("PASS offline deletion reached Android Trash after restart")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--serial", required=True)
    args = parser.parse_args()
    kit = Path.cwd()
    with tempfile.TemporaryDirectory(prefix="ui-", dir=kit) as folder:
        test(Phone(args.serial), Host(folder, kit/"linux"))
