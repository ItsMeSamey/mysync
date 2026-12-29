"""Linux regression with isolated test identities and an authenticated local link.

From repository root:
cargo build --release --no-default-features --features desktop-provider-owner \
  --bin centeral-provider --bin centeral-account --bin centeral-folders --example replay_pair
python3 tests/qualification/replay/check.py target/release
"""
import json
import subprocess as sp
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "mypass"))
from pair import Host, pair, wait_for

bins = Path(sys.argv[1]).resolve()
fixture = str(bins / "examples/replay_pair")
folder = str(bins / "centeral-folders")


@contextmanager
def serve(host, account):
    p = sp.Popen(**host.command(folder, "--serve", account), stdin=sp.PIPE, stdout=sp.PIPE, text=True)
    def reply():
        for line in p.stdout:
            assert json.loads(line) == {"op": "roots"}
            print("[]", file=p.stdin, flush=True)
    thread = threading.Thread(target=reply, daemon=True)
    thread.start()
    try:
        yield
    finally:
        p.terminate()
        p.wait(timeout=10)
        thread.join(timeout=2)


def check_list(host):
    start = time.monotonic()
    peer, = json.loads(host.run(folder, data={"op": "roots"}))
    reply = host.run(folder, data={"op": "list", "id": peer["id"]}, timeout=16)
    assert json.loads(reply) == []
    print("PASS live folder list %.3fs" % (time.monotonic() - start), flush=True)


def frames(host):
    fields = dict(x.split("=") for x in host.run(fixture, "stats").split())
    return int(fields.get("rx", 0))


def check(source, receiver, warm):
    with source.provider() as state:
        account = state["account"]
        if not warm:
            source.run(fixture, "seed", timeout=1200)
            pair(source, receiver, account)
        hint = source.account("invite", owner=state["owner"])
        receiver.env["PAIR_ENDPOINTS"] = json.dumps(json.loads(hint["payload"])["endpoints"])
        receiver.env["PAIR_ID"] = next(d["id"] for d in state["devices"] if d["local"])
        with serve(source, account), receiver.provider(fixture), serve(receiver, account):
            wait_for("replay start", lambda: frames(receiver) >= 12, 90, .2)
            before = receiver.run(fixture, "events").split()[-1] if warm else None
            check_list(source)
            check_list(receiver)
            # 1,502 rows and one progress request per four rows.
            wait_for("replay traffic", lambda: frames(receiver) >= 1877, 1200, 2)
            if warm:
                wait_for("reverse replay", lambda: frames(source) >= 2252 and frames(receiver) >= 2252, 1200, 2)
            wait_for("last keys", lambda: receiver.run(fixture, "ready") == "true", 120, 1)
            receiver.run(fixture, "read")
            if warm:
                assert before == receiver.run(fixture, "events").split()[-1], "duplicate resource invalidations"
            print("PASS", "duplicate replay" if warm else "initial replay", flush=True)


with tempfile.TemporaryDirectory() as left, tempfile.TemporaryDirectory() as right:
    a, b = Host(left, bins), Host(right, bins)
    a.account("create")
    check(a, b, False)
    check(a, b, True)
