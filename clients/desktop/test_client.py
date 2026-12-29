# SPDX-License-Identifier: MIT
import ctypes as C
import hashlib
import json
import os
from pathlib import Path
import queue
import socket
import struct
import tempfile
import threading
import time
import unittest

L = C.CDLL(str(Path(__file__).with_name("libmysync.so").resolve()))
P = C.c_void_p
U = C.c_ubyte
ID = U * 64
class Slice(C.Structure):
    _fields_ = [("data", P), ("len", C.c_size_t)]
class Identity(C.Structure):
    _fields_ = [("account", ID), ("device", ID)]
def func(name, out, *args):
    fn = getattr(L, "mysync_v1_" + name)
    fn.restype = out
    fn.argtypes = args
    return fn
open_client = func("client_open", C.c_int32, P, C.POINTER(P), C.POINTER(Identity))
free_client = func("client_free", None, P)
cancel_new = func("cancel_new", P)
cancel_request = func("cancel_request", None, P)
cancel_free = func("cancel_free", None, P)
buffer_free = func("buffer_free", None, P)
buffer_data = func("buffer_data", P, P)
buffer_len = func("buffer_len", C.c_size_t, P)
register = func("resource_register", C.c_int32, P, P, Slice, Slice)
put = func("resource_put", C.c_int32, P, P, Slice, Slice, Slice)
delete = func("resource_delete", C.c_int32, P, P, Slice, Slice)
get = func("resource_get", C.c_int32, P, P, Slice, Slice, C.POINTER(P))
seal = func("resource_seal", C.c_int32, P, P, Slice, Slice, C.POINTER(P))
unseal = func("resource_open", C.c_int32, P, P, Slice, Slice, C.POINTER(P))
roster = func("roster", C.c_int32, P, P, C.POINTER(P))
keyboard_offer = func("keyboard_offer", C.c_int32, P, P, Slice)
roster_len = func("roster_len", C.c_size_t, P)
roster_id = func("roster_id", C.c_int32, P, C.c_size_t, C.POINTER(U))
roster_free = func("roster_free", None, P)

def sl(b):
    if not b:
        return Slice(None, 0)
    arr = C.create_string_buffer(b)
    s = Slice(C.cast(arr,P), len(b))
    s.keep = arr
    return s

ACCOUNT = b"a" * 64
DEVICE = b"b" * 64
TOKEN = "0f" * 32
GREETING = b"ORE1" + ACCOUNT + DEVICE
RESOURCE = b"ab.C_1-"
KEY = "k\u00e9".encode()
LABEL = b"resource"
def be(n):
    return struct.pack(">I", n)
def frame(op, *fields):
    data = bytes((op,)) + b"".join(be(len(v)) + v for v in fields)
    return b"\x02" + ACCOUNT + be(len(data)) + data
def val(b):
    return b"\x02" + be(len(b)) + b
def recvexact(s, size):
    result = b""
    while len(result) < size:
        p = s.recv(size - len(result))
        if not p:
            raise AssertionError("early EOF")
        result += p
    return result

class Server:
    def __enter__(self):
        self.temp = tempfile.TemporaryDirectory(prefix="ms-")
        self.base = Path(self.temp.name)
        self.center = self.base / "centeral"
        self.center.mkdir(mode=0o700)
        self.endpoint = self.center / "endpoint.json"
        self.endpoint.write_text(json.dumps({"port": 1, "token": TOKEN})+"\n")
        self.endpoint.chmod(0o600)
        digest = hashlib.sha256(b"MySync owned local resource endpoint v1\x00"+TOKEN.encode()).hexdigest()[:24]
        self.sockpath = self.center / ("resource-"+digest+".sock")
        self.env = dict(os.environ)
        os.environ["XDG_RUNTIME_DIR"] = str(self.base)
        self.tasks = queue.Queue()
        self.errors = queue.Queue()
        self.listener = self.bind()
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()
        return self
    def bind(self):
        s = socket.socket(socket.AF_UNIX)
        s.bind(str(self.sockpath))
        self.sockpath.chmod(0o600)
        s.listen(4)
        s.settimeout(2)
        return s
    def serve(self):
        while True:
            task = self.tasks.get()
            try:
                if task is None:
                    return
                with self.listener.accept()[0] as conn:
                    conn.settimeout(3)
                    task(conn)
            except BaseException as exc:
                self.errors.put(exc)
            finally:
                self.tasks.task_done()
    def script(self, fn):
        self.tasks.put(fn)
    def normal(self, expected, response=None, greeting=GREETING):
        def task(s):
            # Fragment both directions to test exact read loops.
            for offset in range(0,len(greeting),17):
                s.sendall(greeting[offset:offset+17])
            assert recvexact(s,len(expected)) == expected
            if response is not None:
                for offset in range(0,len(response),4096):
                    s.sendall(response[offset:offset+4096])
        self.script(task)
    def check(self):
        self.tasks.join()
        if not self.errors.empty():
            raise self.errors.get()
    def connect(self):
        self.normal(b"\x00")
        out, identity = P(), Identity()
        assert open_client(None,C.byref(out),C.byref(identity)) == 0
        assert bytes(identity.account)==ACCOUNT and bytes(identity.device)==DEVICE
        self.check()
        return out
    def __exit__(self,*_):
        self.tasks.put(None)
        self.thread.join(7)
        self.listener.close()
        os.environ.clear()
        os.environ.update(self.env)
        self.temp.cleanup()
        assert not self.thread.is_alive()
        if not self.errors.empty():
            raise self.errors.get()

class ClientTests(unittest.TestCase):
    def test_exact_operations(self):
        with Server() as s:
            cl = s.connect()
            try:
                s.normal(frame(1,RESOURCE,LABEL), b"\x01")
                self.assertEqual(register(cl,None,sl(RESOURCE),sl(LABEL)),0)
                s.normal(frame(3,RESOURCE,KEY,b"\x00\xff"),b"\x01")
                self.assertEqual(put(cl,None,sl(RESOURCE),sl(KEY),sl(b"\x00\xff")),0)
                out=P(999)
                s.normal(frame(2,RESOURCE,KEY),val(b"\x00\xff"))
                self.assertEqual(get(cl,None,sl(RESOURCE),sl(KEY),C.byref(out)),0)
                self.assertEqual(C.string_at(buffer_data(out),buffer_len(out)),b"\x00\xff")
                buffer_free(out)
                s.normal(frame(2,RESOURCE,KEY),val(b""))
                self.assertEqual(get(cl,None,sl(RESOURCE),sl(KEY),C.byref(out)),0)
                self.assertTrue(out.value)
                self.assertEqual(buffer_len(out),0)
                buffer_free(out)
                s.normal(frame(2,RESOURCE,KEY),b"\x03")
                self.assertEqual(get(cl,None,sl(RESOURCE),sl(KEY),C.byref(out)),1)
                self.assertFalse(out.value)
                s.normal(frame(4,RESOURCE,KEY),b"\x00")
                self.assertEqual(delete(cl,None,sl(RESOURCE),sl(KEY)),2)
                s.normal(frame(4,RESOURCE,KEY),b"\x01")
                self.assertEqual(delete(cl,None,sl(RESOURCE),sl(KEY)),0)
                s.normal(frame(5,RESOURCE,b""),val(b"sealed"))
                self.assertEqual(seal(cl,None,sl(RESOURCE),sl(b""),C.byref(out)),0)
                self.assertEqual(C.string_at(buffer_data(out),buffer_len(out)),b"sealed")
                buffer_free(out)
                s.normal(frame(6,RESOURCE,b"sealed"),val(b""))
                self.assertEqual(unseal(cl,None,sl(RESOURCE),sl(b"sealed"),C.byref(out)),0)
                self.assertEqual(buffer_len(out),0)
                buffer_free(out)
                ids=(b"a"*64, DEVICE, b"f"*64)
                s.normal(frame(7),val(b"\x00\x03"+b"".join(ids)))
                self.assertEqual(roster(cl,None,C.byref(out)),0)
                self.assertEqual(roster_len(out),3)
                for i,expected in enumerate(ids):
                    actual=ID()
                    self.assertEqual(roster_id(out,i,actual),0)
                    self.assertEqual(bytes(actual),expected)
                actual=ID(*([1]*64))
                self.assertEqual(roster_id(out,3,actual),5)
                self.assertEqual(bytes(actual),b"\0"*64)
                roster_free(out)
                s.check()
            finally:
                free_client(cl)
    def test_keyboard_offer_exact_half_close_and_receipts(self):
        with Server() as s:
            cl = s.connect()
            try:
                for invalid in (b"", b"a"*127, b"a"*129, b"A"*128, b"z"*128):
                    self.assertEqual(keyboard_offer(cl,None,sl(invalid)),5)
                proof = b"01ab"*32
                for response, expected in ((b"\x01",0),(b"\x03",1),(b"\x00",2),(b"",3),(b"\x01x",3)):
                    def check(conn):
                        conn.sendall(GREETING)
                        assert recvexact(conn,193)==b"\x04"+ACCOUNT+proof
                        assert conn.recv(1)==b""
                        if response: conn.sendall(response)
                    s.script(check)
                    self.assertEqual(keyboard_offer(cl,None,sl(proof)),expected)
                    s.check()
            finally:
                free_client(cl)

    def test_boundaries_and_invalid_arguments(self):
        with Server() as s:
            cl=s.connect()
            try:
                out=P(999)
                for bad in (b"",b".",b"..",b"a/b",b"z"*129,b"\xc3\xa9"):
                    self.assertEqual(get(cl,None,sl(bad),sl(KEY),C.byref(out)),5)
                    self.assertIsNone(out.value)
                for bad in (b"",b"x"*4097,b"\0",b"\xc0\xaf",b"\xed\xa0\x80",b"\xc2\x80",b"\xf4\x90\x80\x80",b"\x7f"):
                    self.assertEqual(get(cl,None,sl(RESOURCE),sl(bad),C.byref(out)),5)
                self.assertEqual(unseal(cl,None,sl(RESOURCE),sl(b""),C.byref(out)),5)
                self.assertEqual(put(cl,None,sl(RESOURCE),sl(KEY),Slice(None,1)),5)
                self.assertEqual(put(cl,None,sl(RESOURCE),sl(KEY),sl(b"x"*(3*1024*1024+1))),5)
                maximum=b"\x00\xfe"*(3*1024*1024//2)
                resource=b"x"*128
                key=b"k"*4096
                s.normal(frame(3,resource,key,maximum),b"\x01")
                self.assertEqual(put(cl,None,sl(resource),sl(key),sl(maximum)),0)
                s.normal(frame(2,resource,key),val(maximum))
                self.assertEqual(get(cl,None,sl(resource),sl(key),C.byref(out)),0)
                self.assertEqual(C.string_at(buffer_data(out),buffer_len(out)),maximum)
                buffer_free(out)
                s.check()
            finally:
                free_client(cl)
    def test_unknown_and_malformed_responses(self):
        with Server() as s:
            cl=s.connect()
            try:
                out=P(999)
                for response in (b"",b"\x01",b"\xff",b"\x02",b"\x02"+be(1),b"\x02"+be(3*1024*1024+1),val(b"ok")+b"trailing"):
                    s.normal(frame(2,RESOURCE,KEY),response)
                    self.assertEqual(get(cl,None,sl(RESOURCE),sl(KEY),C.byref(out)),3)
                    self.assertFalse(out.value)
                for ids in (b"",b"\x00\x01"+b"a"*64,b"\x00\x02"+DEVICE+DEVICE,b"\x00\x02"+DEVICE+b"a"*64,b"\x00\x02"+DEVICE+b"F"*64,b"\x00\x01"+DEVICE+b"x"):
                    s.normal(frame(7),val(ids))
                    self.assertEqual(roster(cl,None,C.byref(out)),3)
                    self.assertFalse(out.value)
                s.normal(frame(3,RESOURCE,KEY,b""),b"\x01x")
                self.assertEqual(put(cl,None,sl(RESOURCE),sl(KEY),sl(b"")),3)
                s.check()
            finally:
                free_client(cl)
    def test_identity_and_generation(self):
        with Server() as s:
            cl=s.connect()
            try:
                for changed in (b"ORE1"+b"d"*64+DEVICE,b"ORE1"+ACCOUNT+b"c"*64):
                    def reject(conn):
                        conn.sendall(changed)
                        assert conn.recv(1)==b""
                    s.script(reject)
                    self.assertEqual(delete(cl,None,sl(RESOURCE),sl(KEY)),7)
                    s.check()
                s.sockpath.unlink()
                other=s.bind()
                try:
                    self.assertEqual(delete(cl,None,sl(RESOURCE),sl(KEY)),4)
                    other.settimeout(0.05)
                    with self.assertRaises(socket.timeout):
                        other.accept()
                finally:
                    other.close()
            finally:
                free_client(cl)
    def test_discovery_refuses_bad_metadata(self):
        with Server() as s:
            good=s.endpoint.read_bytes()
            out=P(999); ident=Identity()
            for mode in (0o644,0o660):
                s.endpoint.chmod(mode)
                self.assertEqual(open_client(None,C.byref(out),C.byref(ident)),4)
                self.assertFalse(out.value)
            s.endpoint.chmod(0o600)
            for raw in (b"{}",b"x"*4097,b'{"port":0,"token":"'+TOKEN.encode()+b'"}',b'{"port":1,"token":"'+TOKEN.upper().encode()+b'"}'):
                s.endpoint.write_bytes(raw)
                self.assertEqual(open_client(None,C.byref(out),C.byref(ident)),4)
            s.endpoint.write_bytes(good)
            target=s.endpoint.with_name("target.json")
            s.endpoint.rename(target)
            s.endpoint.symlink_to(target)
            self.assertEqual(open_client(None,C.byref(out),C.byref(ident)),4)
            s.endpoint.unlink()
            target.rename(s.endpoint)
            s.sockpath.chmod(0o666)
            self.assertEqual(open_client(None,C.byref(out),C.byref(ident)),4)
            s.sockpath.chmod(0o600)
            cl=s.connect(); free_client(cl)
    def test_cancellation_before_and_after_send(self):
        with Server() as s:
            cl=s.connect()
            try:
                c=cancel_new()
                cancel_request(c)
                self.assertEqual(delete(cl,c,sl(RESOURCE),sl(KEY)),6)
                self.assertEqual(delete(cl,c,sl(RESOURCE),sl(KEY)),8)
                cancel_free(c)
                for after,status in ((False,6),(True,3)):
                    c=cancel_new()
                    reached=threading.Event()
                    def block(conn):
                        if after:
                            conn.sendall(GREETING)
                            expected=frame(4,RESOURCE,KEY)
                            assert recvexact(conn,len(expected))==expected
                        reached.set()
                        assert conn.recv(1)==b""
                    s.script(block)
                    result=[]
                    t=threading.Thread(target=lambda: result.append(delete(cl,c,sl(RESOURCE),sl(KEY))))
                    t.start()
                    self.assertTrue(reached.wait(2))
                    self.assertEqual(delete(cl,c,sl(RESOURCE),sl(KEY)),8)
                    cancel_request(c)
                    t.join(2)
                    self.assertFalse(t.is_alive())
                    self.assertEqual(result,[status])
                    cancel_free(c)
                    s.check()
            finally:
                free_client(cl)

    def test_protocol_version_and_no_ambient_fallback(self):
        with Server() as s:
            out=P(999); ident=Identity()
            for greeting in (b"ORE2"+ACCOUNT+DEVICE,b"ORE1"+b"A"*64+DEVICE):
                def bad(conn):
                    conn.sendall(greeting)
                    assert conn.recv(1)==b""
                s.script(bad)
                self.assertEqual(open_client(None,C.byref(out),C.byref(ident)),4)
                self.assertFalse(out.value)
                s.check()
            os.environ["XDG_RUNTIME_DIR"]="/nonexistent-mysync-fixture"
            os.environ["XDG_CONFIG_HOME"]=str(s.base)
            self.assertEqual(open_client(None,C.byref(out),C.byref(ident)),4)
            os.environ["XDG_RUNTIME_DIR"]="relative"
            cl=s.connect(); free_client(cl)

    def test_concurrent_client_calls(self):
        with Server() as s:
            cl=s.connect()
            try:
                tokens=[cancel_new(),cancel_new()]
                result=[None,None]
                s.normal(frame(4,RESOURCE,KEY),b"\x01")
                s.normal(frame(4,RESOURCE,KEY),b"\x01")
                def run(i):
                    result[i]=delete(cl,tokens[i],sl(RESOURCE),sl(KEY))
                threads=[threading.Thread(target=run,args=(i,)) for i in range(2)]
                for t in threads:t.start()
                for t in threads:t.join(3)
                self.assertEqual(result,[0,0])
                self.assertTrue(all(not t.is_alive() for t in threads))
                for c in tokens:cancel_free(c)
                s.check()
            finally:
                free_client(cl)

    def test_absolute_call_deadline(self):
        with Server() as s:
            cl=s.connect()
            try:
                def slow(conn):
                    conn.sendall(GREETING)
                    expected=frame(2,RESOURCE,KEY)
                    assert recvexact(conn,len(expected))==expected
                    conn.settimeout(35)
                    # A valid value header followed by an incomplete payload;
                    # no cancellation token and no server-side timeout.
                    conn.sendall(b"\x02"+be(32)+b"x")
                    assert conn.recv(1)==b""
                s.script(slow)
                out=P(999)
                start=time.monotonic()
                self.assertEqual(get(cl,None,sl(RESOURCE),sl(KEY),C.byref(out)),3)
                elapsed=time.monotonic()-start
                self.assertGreaterEqual(elapsed,29.8)
                self.assertLess(elapsed,31.5)
                self.assertFalse(out.value)
                s.check()
            finally:
                free_client(cl)

    def test_connect_ceiling_when_backlog_full(self):
        with Server() as s:
            s.listener.listen(0)
            pending=socket.socket(socket.AF_UNIX)
            try:
                pending.connect(str(s.sockpath))
                out=P(999); ident=Identity()
                start=time.monotonic()
                self.assertEqual(open_client(None,C.byref(out),C.byref(ident)),4)
                self.assertLess(time.monotonic()-start,2.2)
                self.assertFalse(out.value)
            finally:
                pending.close()

if __name__=="__main__":
    unittest.main(verbosity=2)
