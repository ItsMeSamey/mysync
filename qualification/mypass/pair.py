#!/usr/bin/env python3
"""Two fresh, private roots. ADB carries commands and the invite, never vault data."""
import argparse
import json
import os
from pathlib import Path
import re
import shlex
import subprocess as sp
import tempfile
import time
from contextlib import ExitStack, contextmanager


def log(message):
    print(message, flush=True)


def wait_for(label, probe, seconds=90, delay=1):
    deadline = time.monotonic() + seconds
    while True:
        result = probe()
        if result:
            return result
        if time.monotonic() >= deadline:
            raise TimeoutError(label)
        time.sleep(delay)


class Host:
    def __init__(self, root, binaries, adb=None):
        self.root = str(root)
        self.bin = str(binaries)
        self.adb = adb
        self.path = self.root + "/test.vault"
        self.env = dict(HOME=self.root, TMPDIR=self.root, XDG_CONFIG_HOME=self.root + "/config",
                        XDG_DATA_HOME=self.root + "/data", XDG_RUNTIME_DIR=self.root + "/run",
                        XDG_CACHE_HOME=self.root + "/cache")
        self.run("mkdir", "-p", self.env["XDG_RUNTIME_DIR"])

    def command(self, *args, provider=False):
        if not self.adb:
            return dict(args=list(args), env=self.env, cwd=self.root)
        setup = "umask 077; cd " + self.root + " || exit 1; export " + shlex.join(
            [k+"="+v for k,v in self.env.items()]) + "; "
        if provider:
            setup += "echo $$ >provider.pid; "
        return dict(args=self.adb + ["shell","-T",setup+"exec "+shlex.join(args)])

    def run(self, *args, data=None, timeout=160):
        raw = b"" if data is None else json.dumps(data).encode()
        return sp.run(**self.command(*args), input=raw, stdout=sp.PIPE,
                      check=True, timeout=timeout).stdout.decode().strip()

    def account(self, op="status", **kwargs):
        reply = json.loads(self.run(self.bin+"/centeral-account",data=dict(op=op,**kwargs)))
        if "error" in reply:
            raise RuntimeError(op + ": " + reply["error"])
        return reply

    def vault(self, op="state"):
        return self.run(self.bin+"/vault",self.path,op)

    def sync(self, account):
        self.run(self.bin+"/mypass-sync",data=dict(path=self.path, password="test fixture only",
                                                 account=account,origin="81"*16))

    def receive(self, account, expected):
        def attempt():
            self.sync(account)
            state = self.vault()
            log("  observed " + state)
            return state == expected
        wait_for("expected " + expected,attempt,120,3)

    @contextmanager
    def provider(self, fixture=None):
        exe = fixture or self.bin + "/centeral-provider"
        process = sp.Popen(**self.command(exe,provider=True),
                           stdin=sp.PIPE if fixture else sp.DEVNULL,
                           stdout=sp.PIPE if fixture else sp.DEVNULL)
        try:
            def ready():
                if process.poll() is not None:
                    raise RuntimeError("provider exited during startup")
                status = self.account()
                return status if status["account"] else None
            yield wait_for("provider readiness",ready,65)
        finally:
            if process.poll() is None:
                if fixture:
                    process.communicate(b"\n",timeout=30)
                elif self.adb:
                    # Stop only the executable in this fresh test directory.
                    stop = ('pid=$(cat '+self.root+'/provider.pid) && '
                            '[ "$(readlink /proc/$pid/exe)" = "'+exe+'" ] && kill -TERM "$pid"')
                    sp.run(self.adb+["shell","-T",stop],check=True,timeout=10)
                else:
                    process.terminate()
            if process.wait(timeout=45):
                raise RuntimeError("provider shutdown failed")


@contextmanager
def phone(directory,serial):
    adb = ["adb","-s",serial]
    root = sp.check_output(adb+["shell","-T","mktemp -d /data/local/tmp/mypass.XXXXXXXX"],
                           text=True,timeout=15).strip()
    if not re.fullmatch(r"/data/local/tmp/mypass\.[a-zA-Z0-9]{8}",root):
        raise RuntimeError("unexpected temporary directory")
    log("Android temporary root " + root)
    try:
        sp.run(adb+["push",str(directory),root+"/"],check=True,timeout=120)
        sp.run(adb+["shell","-T","chmod 700 "+root+"/android/*"],check=True,timeout=10)
        yield Host(root,root+"/android",adb)
    finally:
        sp.run(adb+["shell","-T","rm -rf "+root],check=True,timeout=15)


def pair(pc, mobile, account):
    from concurrent.futures import ThreadPoolExecutor
    name = "Android-" + os.urandom(6).hex()
    invite = pc.account("invite",owner=pc.account()["owner"])
    payload = invite["payload"]
    log("Pairing with full invite, endpoint hints: " + str(len(json.loads(payload)["endpoints"])))
    with ThreadPoolExecutor(max_workers=1) as pool:
        join = pool.submit(mobile.account,"join",code=payload,name=name)
        def pending():
            if join.done():
                join.result()
                raise RuntimeError("join finished before approval")
            state = pc.account()
            reviews = state["requests"]
            if reviews:
                if len(reviews)!=1 or reviews[0]["name"]!=name or state["account"]!=account:
                    raise RuntimeError("unexpected pairing request")
                return state
        state = wait_for("matching pairing request",pending,70)
        pc.account("accept",owner=state["owner"],id=state["requests"][0]["id"])
        join.result(timeout=60)
    log("PASS exact pairing approval")


def stage_original_android_layout(mobile, account):
    # Only a fresh ADB fixture, after its provider has stopped.
    if not mobile.adb or not re.fullmatch(r"/data/local/tmp/mypass\.[a-zA-Z0-9]{8}", mobile.root):
        raise RuntimeError("temporary Android root required")
    if not re.fullmatch("[0-9a-f]{64}", account):
        raise RuntimeError("unexpected test account")
    mobile.run("mv", "data/centeral/accounts", "data/accounts")
    mobile.run("mv", "data/accounts/" + account + "/device-seed", "device-seed")
    mobile.run("mv", "config/centeral/account.json", "account.json")
    if not mobile.account().get("offline"):
        raise RuntimeError("original account was not detected")
    for entry in ("config/centeral/account.json", "data/accounts/" + account + "/device-seed"):
        mobile.run("test", "!", "-e", entry)


def test(pc, mobile=None, fixture=None, bridge_upgrade=False):
    pc.account("create")
    pc.vault("create")
    pc.vault("add")
    with pc.provider(fixture) as state:
        account = state["account"]
        pc.sync(account)
        assert pc.vault()=="first"
        log("PASS initial encrypted publication")
        if not mobile:
            for op,expected in (("edit","second"),("delete","deleted")):
                pc.vault(op)
                pc.sync(account)
                assert pc.vault()==expected
            log("PASS local edit and delete")
            return
        mobile.vault("create")
        pair(pc,mobile,account)
        with mobile.provider() as linked:
            assert linked["account"]==account
            def linked_roster():
                left,right = pc.account(),mobile.account()
                return (len(left["devices"])==2 and
                    {d["id"] for d in left["devices"]} == {d["id"] for d in right["devices"]} and
                    {d["id"] for d in left["devices"] if d["local"]} !=
                    {d["id"] for d in right["devices"] if d["local"]})
            wait_for("matching linked rosters",linked_roster)
            original_ids = {d["id"] for d in mobile.account()["devices"] if d["local"]}
            log("PASS distinct devices on one account")
            mobile.receive(account,"first")
            log("PASS Linux insert reached Android")
            mobile.vault("edit")
            mobile.sync(account)
            pc.receive(account,"second")
            log("PASS Android edit reached Linux")
        pc.vault("delete")
        pc.sync(account)
        assert pc.vault()=="deleted" and mobile.vault()=="second"
        log("PASS deletion while Android disconnected")
        if bridge_upgrade:
            stage_original_android_layout(mobile, account)
        with mobile.provider() as linked:
            assert linked["account"]==account
            if bridge_upgrade:
                assert {d["id"] for d in linked["devices"] if d["local"]} == original_ids
                log("PASS original Android layout kept the account and device identity")
            mobile.receive(account,"deleted")
            pc.sync(account)
            assert pc.vault()=="deleted"
            log("PASS reconnect and deletion on both devices")


if __name__=="__main__":
    parser=argparse.ArgumentParser()
    parser.add_argument("--kit",type=Path,default=Path.cwd())
    mode=parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--serial")
    mode.add_argument("--local",type=Path,help="Cloud only: network-disabled provider fixture")
    parser.add_argument("--bridge-upgrade", action="store_true", help="reopen a synthetic original Android profile")
    args=parser.parse_args()
    if args.bridge_upgrade and not args.serial:
        parser.error("--bridge-upgrade requires --serial")
    if not __debug__:
        raise RuntimeError("run with assertions enabled")
    kit=args.kit.resolve()
    with ExitStack() as stack:
        temp=stack.enter_context(tempfile.TemporaryDirectory(prefix="mypass-",dir=kit))
        pc=Host(temp,kit/"linux")
        if args.local:
            test(pc,fixture=str(args.local.resolve()))
        else:
            test(pc,stack.enter_context(phone(kit/"android",args.serial)),bridge_upgrade=args.bridge_upgrade)
