# SPDX-License-Identifier: Apache-2.0
"""Isolated synthetic provider integration test. No production enrollment authority."""
from contextlib import ExitStack
from pathlib import Path
import json
import os
import secrets
import select
import socket
import subprocess
import sys
import time

TEST = 'net::qualification_worker::namespace_peer'
APP = 'com.centeral.qa'
PROTOCOL = 'qa.synthetic.mail.records.v1'
CLI = '/app/mail-test'
RETIRED = dict(complete=True, payload_jobs_joined=True, echo_tasks_joined=True,
               provider_retired=True, network_tasks_joined=True)


def check(condition, stage):
    if not condition:
        raise RuntimeError(stage)


def wait_for(fn, stage, seconds=12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if fn():
            return
        time.sleep(0.1)
    raise RuntimeError(stage + ' timeout')


class Worker:
    def __init__(self, name, cfg, stack):
        self.name = name
        self.cursor = 0
        self.buffer = b''
        base = Path('/tmp') / name
        base.mkdir(mode=0o700)
        config = base / 'fixture.json'
        config.write_text(json.dumps(dict(cfg, host='127.0.0.1', port=0, data=str(base / 'state'))))
        self.proc = subprocess.Popen(
            ['/worker','--ignored','--exact','--nocapture','--test-threads=1',TEST],
            cwd=base, env=dict(HOME=str(base), TMPDIR=str(base), XDG_RUNTIME_DIR=str(base),
                               CENTERAL_QA_CONFIG=str(config), LC_ALL='C'),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0)
        self.stopping = False
        self.started = False
        stack.callback(self.stop)
        ready = self.read('startup', 52)
        config.unlink()
        check(ready.get('ready') is True and ready.get('dht_port'), name+' startup')
        self.started = True
        self.port = ready['dht_port']
        self.account = ready['key']
        self.device = ready['device_id']
        print(name, 'ready', flush=True)

    def read(self, stage, timeout=12):
        deadline = time.monotonic() + timeout
        while True:
            if b'\n' not in self.buffer:
                check(select.select([self.proc.stdout], [], [], max(0, deadline-time.monotonic()))[0],
                      self.name+' '+stage+' read timeout')
                piece = os.read(self.proc.stdout.fileno(), 8192)
                check(piece, self.name+' '+stage+' early EOF')
                self.buffer += piece
                check(len(self.buffer) < 2097152, self.name+' response limit')
                continue
            line, self.buffer = self.buffer.split(b'\n',1)
            line = line.removeprefix(('test '+TEST+' ... ').encode())
            if line.startswith(b'QA '):
                return json.loads(line[3:])

    def command(self, action, **fields):
        line = json.dumps(dict(action=action, **fields), separators=(',',':')).encode()+b'\n'
        check(len(line)<4096 and self.proc.stdin.write(line)==len(line), 'worker input')
        return self.read(action)

    def request(self, op, result, **fields):
        reply = self.command('request', request=dict(operation=op, **fields))
        r = reply.get('ok',{})
        check(r.get('result')==result, self.name+' '+op+' unexpected result')
        return r.get('data')

    def generation(self, peer):
        status = self.command('status')['ok']
        matches = [c for c in status['connections'] if c['key']==peer.device and not c['closing']]
        return matches[0]['generation'] if len(matches)==1 else None

    def roster(self, other):
        devices = self.request('list_devices','devices')
        check(len(devices)==2 and all(not d['revoked'] for d in devices) and
              {d['id']:d['current'] for d in devices}=={self.device:True,other.device:False},
              self.name+' roster')
        identity = self.request('get_identity','identity')
        check(identity['public_key']==self.account, self.name+' identity')

    def events(self):
        result = self.request('poll_events','events',after_sequence=self.cursor,limit=64)
        for row in result:
            check(row['sequence']>self.cursor, 'nonmonotonic event cursor')
            self.cursor = row['sequence']
        return [row['event'] for row in result]

    def begin_stop(self):
        if self.started and not self.stopping:
            line = b'{"action":"stop"}\n'
            check(self.proc.stdin.write(line)==len(line), 'worker stop input')
            self.stopping = True

    def stop(self):
        try:
            if self.started:
                self.begin_stop()
                check(self.read('stop',52)==RETIRED, self.name+' retirement incomplete')
                check(self.proc.wait(timeout=8)==0, self.name+' test failed')
                print(self.name,'provider retired and tasks joined',flush=True)
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait()


def context(worker, other, sid, initiator):
    session = worker.request('get_session','session',session_id=sid)
    peer = worker.request('get_session_peer','session_peer',session_id=sid)
    ctx = worker.request('get_session_write_context','session_write_context',session_id=sid)
    check(session['id']==sid and session['owner_app']==APP and session['protocol']==PROTOCOL
          and session['transport']=='reliable_stream' and session['status']=='open'
          and session['target']==dict(type='device',device_id=other.device if initiator else worker.device),
          'session scope')
    check(peer['account_public_key']==worker.account and peer['device_id']==other.device
          and peer['initiated_by_local'] is initiator and peer['session_id']==sid, 'peer scope')
    generation = worker.generation(other)
    check(ctx['provider_generation'] and generation and ctx['peer_transport_generation']==generation
          and ctx['session_id']==sid and ctx['session_created_at']==session['created_at']
          and ctx['expected_account']==worker.account and ctx['expected_local_device']==worker.device
          and ctx['expected_peer_device']==other.device and ctx['expected_protocol']==PROTOCOL
          and ctx['expected_initiated_by_local'] is initiator, 'write scope')
    return ctx


def open_session(a,b):
    for w in (a,b):
        app = w.request('register_app','app',display_name='Synthetic mail QA',protocols=[PROTOCOL])
        check(app['id']==APP,'unexpected SDK identity')
    wait_for(lambda: a.generation(b) and b.generation(a),'private peer connection',40)
    print('owned QA transport connected',flush=True)
    target = dict(type='device',device_id=b.device)
    start = a.request('open_session','session',target=target,protocol=PROTOCOL,
                      transport='reliable_stream',metadata={})
    sid = start['id']
    def requested():
        for event in b.events():
            if event['type']=='session_requested':
                check(event['id']==sid and event['owner_app']==APP and event['target']==target
                      and event['protocol']==PROTOCOL and event['transport']=='reliable_stream',
                      'wrong incoming session')
                return True
        return False
    wait_for(requested,'QA session request')
    b.request('accept_session','applied',session_id=sid)
    wait_for(lambda: all(w.request('get_session','session',session_id=sid)['status']=='open'
                         for w in (a,b)), 'QA session open')
    return context(a,b,sid,True),context(b,a,sid,False)


def exchange(sender,receiver,ctx,body):
    check(0<len(body)<=768,'invalid QA record length')
    wire=len(body).to_bytes(4,'big')+body
    sender.request('session_write_if_current','applied',context=ctx,payload=list(wire))
    buf=bytearray()
    def delivered():
        for event in receiver.events():
            if event['type']=='session_data':
                check(event['session_id']==ctx['session_id'],'wrong session')
                buf.extend(event['payload'])
                check(wire.startswith(buf),'payload differs')
        return buf==wire
    wait_for(delivered,'QA delivery')
    return bytes(buf[4:])


def cli(action, data=b'', expected=0):
    args = [CLI, action]
    if action!='emit':
        args.append('/tmp/receiver')
    p = subprocess.run(args, input=data, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=8)
    check(p.returncode==expected, 'mail-test '+action+' unexpected exit')
    return p.stdout


def exercise(a,b):
    check(a.account==b.account and a.device!=b.device,'independent same-owner peers')
    a.roster(b)
    b.roster(a)
    print('both SDK owners and rosters verified',flush=True)
    left,right=open_session(a,b)
    if Path(CLI).is_file():
        Path('/tmp/receiver').mkdir(mode=0o700)
        record=cli('emit')
        first=exchange(a,b,left,record)
        check(not cli('crash',first,73),'early ACK')
        second=exchange(a,b,left,record)
        ack=cli('replay',second)
        check(ack==b'REPLAY_OK\n' and exchange(b,a,right,ack)==ack,'missing replay ACK')
        print('QA metadata crash before ACK, exact replay and ACK verified',flush=True)
    else:
        record=b'{"version":1,"id":"qa-mail-1","subject":"synthetic","revision":1}'
        check(exchange(a,b,left,record)==record,'missing synthetic QA message')
        check(exchange(b,a,right,b'qa-mail-1:received')==b'qa-mail-1:received','missing QA response')
        print('QA transport smoke only, no crash/replay',flush=True)
    a.request('close_session','applied',session_id=left['session_id'])
    wait_for(lambda: all(w.request('get_session','session',session_id=left['session_id'])['status']=='closed'
                         for w in (a,b)), 'QA session close')
    for w,ctx in ((a,left),(b,right)):
        reply=w.command('request',request=dict(operation='session_write_if_current',context=ctx,payload=[0]))
        check('error' in reply, 'closed write accepted')
    print('two closed-context denials verified',flush=True)


def main():
    check(Path.cwd()==Path('/tmp') and {n for _,n in socket.if_nameindex()}=={'lo'}
          and os.statvfs('/worker').f_flag & os.ST_RDONLY and not Path('/home').exists(),
          'isolation check')
    os.umask(0o077)
    for kind in (socket.SOCK_DGRAM,socket.SOCK_STREAM):
        with socket.socket(socket.AF_INET,kind) as probe:
            probe.bind(('127.0.0.1',0))
    with ExitStack() as stack:
        bootstrap=Worker('bootstrap',dict(seed=secrets.token_hex(32),bootstrap=[],ephemeral=False),stack)
        devices=[secrets.token_hex(32),secrets.token_hex(32)]
        common=dict(account_seed=secrets.token_hex(32),fixture_device_seeds=devices,
                    bootstrap=['127.0.0.1:'+str(bootstrap.port)],ephemeral=False)
        a=Worker('first',dict(common,seed=devices[0]),stack)
        b=Worker('second',dict(common,seed=devices[1]),stack)
        try:
            exercise(a,b)
        finally:
            a.begin_stop()
            b.begin_stop()
    print('DUAL_QA_PASS synthetic providers only, no enrollment or production activation')


if __name__=='__main__':
    try:
        main()
    except Exception as exc:
        # Never dump raw worker responses, fixture seeds, public IDs or payloads.
        print('DUAL_QA_FAILED',str(exc) if type(exc) is RuntimeError else type(exc).__name__,file=sys.stderr)
        sys.exit(1)
