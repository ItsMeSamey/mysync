#!/usr/bin/env python3
"""Private topology/application tests. Invoke through qualify-network.sh, not directly.

The namespace guard runs before creating interfaces. All subprocesses are
owned test peers; the private WAN has no outside default route.
"""
import json,os,queue,secrets,subprocess,sys,threading,time,traceback,socket,struct
from pathlib import Path
OUT=Path(os.environ['CENTERAL_QA_DIR']); WORKER=(OUT/'worker-path.txt').read_text().strip()
MODE=os.environ.get('CENTERAL_QA_MODE','cone'); RUN=OUT/os.environ.get('CENTERAL_QA_RUN','matrix-'+MODE);RUN.mkdir(exist_ok=True)
assert os.readlink('/proc/self/ns/net')!=os.environ['CENTERAL_QA_HOST_NETNS']
results=[];workers=[]
def sh(*args,input=None):
 r=subprocess.run(args,input=input,text=True,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
 if r.returncode:raise RuntimeError(f'{args}: {r.stderr}')
 return r.stdout
def ns(name,*args,input=None):return sh('nsenter','--net=/run/netns/'+name,'--',*args,input=input.replace('} }','}\n}') if input is not None and args[:1]==('nft',) else input)
def setup():
 sh('ip','link','set','lo','up');sh('ip','link','add','wan0','type','bridge');sh('ip','link','set','wan0','up')
 for host in range(250,255):sh('ip','addr','add',f'198.18.0.{host}/24','dev','wan0')
 for n,peer in [(1,'a'),(2,'b')]:
  router='nat'+str(n)
  for name in (router,peer):sh('ip','netns','add',name);ns(name,'ip','link','set','lo','up')
  sh('ip','link','add','w'+str(n),'type','veth','peer','name','r'+str(n));sh('ip','link','set','r'+str(n),'netns',router)
  sh('ip','link','set','w'+str(n),'master','wan0');sh('ip','link','set','w'+str(n),'up')
  ns(router,'ip','link','set','r'+str(n),'name','wan');ns(router,'ip','addr','add',f'198.18.0.{n}/24','dev','wan');ns(router,'ip','link','set','wan','up')
  ns(router,'ip','link','add','lan','type','veth','peer','name','client');ns(router,'ip','link','set','client','netns',peer)
  ns(router,'ip','addr','add',f'10.70.{n}.1/24','dev','lan');ns(router,'ip','link','set','lan','up')
  ns(peer,'ip','link','set','client','name','eth0');ns(peer,'ip','addr','add',f'10.70.{n}.2/24','dev','eth0');ns(peer,'ip','link','set','eth0','up');ns(peer,'ip','route','add','default','via',f'10.70.{n}.1')
  ns(router,'sh','-c','printf 1 > '+str(OUT/'private-proc/sys/net/ipv4/ip_forward'))
  if MODE=='routed':
   ns(router,'ip','route','add',f'10.70.{3-n}.0/24','via',f'198.18.0.{3-n}')
   sh('ip','route','add',f'10.70.{n}.0/24','via',f'198.18.0.{n}')
  else:
   rules=f'table ip qa {{ chain nat {{ type nat hook postrouting priority srcnat; ip saddr 10.70.{n}.0/24 oifname "wan" counter masquerade; }} chain forward {{ type filter hook forward priority filter; policy drop; ct state established,related counter accept; ip saddr 10.70.{n}.0/24 counter accept; counter drop; }} }}'
   if MODE=='cone' or os.environ.get('CENTERAL_QA_RELAY_CONE')=='1':
    rules=f'''table ip qa {{
 set ports {{ type inet_service; flags dynamic,timeout; timeout 120s; }}
 map endpoints {{ type inet_service : ipv4_addr; flags dynamic,timeout; timeout 120s; }}
 chain admission {{ type filter hook prerouting priority raw; policy accept;
  iifname "wan" ip protocol udp udp dport != @ports counter drop;
  iifname "lan" ip protocol udp update @ports {{ udp sport timeout 120s }} update @endpoints {{ udp sport timeout 120s : ip saddr }};
 }}
 chain inbound_nat {{ type nat hook prerouting priority dstnat;
  iifname "wan" ip protocol udp udp dport @ports counter dnat ip to udp dport map @endpoints;
 }}
 chain nat {{ type nat hook postrouting priority srcnat;
  ip saddr 10.70.{n}.0/24 oifname "wan" ip protocol udp counter snat ip to 198.18.0.{n} : udp sport;
  ip saddr 10.70.{n}.0/24 oifname "wan" counter snat to 198.18.0.{n};
 }}
 chain forward {{ type filter hook forward priority filter; policy drop;
  ct state established,related counter accept;
  ip saddr 10.70.{n}.0/24 counter accept;
  iifname "wan" ct status dnat counter accept;
 }}
}}'''
   ns(router,'nft','-f','-',input=rules.replace('} chain','}\nchain').replace('} }','}\n}')+'\n')
   if MODE=='relay':
    ns(router,'nft','-f','-',input=f'table inet blockdirect {{ chain forward {{ type filter hook forward priority -20; policy accept; ip daddr 198.18.0.{3-n} counter drop; }} }}\n')
 assert not sh('ip','route','show','default').strip(), 'private WAN must have no outside route'
 (RUN/'topology.txt').write_text(sh('ip','addr')+'\n'+sh('ip','route'))
 for name in ('a','b','nat1','nat2'):
  (RUN/(name+'-network.txt')).write_text(ns(name,'ip','addr')+'\n'+ns(name,'ip','route')+'\nforward='+ns(name,'cat','/proc/sys/net/ipv4/ip_forward')+'\nprivate-forward='+ns(name,'cat',str(OUT/'private-proc/sys/net/ipv4/ip_forward')))
 print('PING_A_BOOTSTRAP',ns('a','ping','-c','1','-W','2','198.18.0.254'),flush=True)
 print('PING_B_BOOTSTRAP',ns('b','ping','-c','1','-W','2','198.18.0.254'),flush=True)
def capture_test_packets():
 sock=socket.socket(socket.AF_PACKET,socket.SOCK_RAW,socket.htons(3))
 sock.settimeout(.5)
 def run():
  with (RUN/'wan-udp-headers.log').open('w') as f:
   while True:
    try:frame=sock.recv(65536)
    except socket.timeout:continue
    except OSError:return
    if len(frame)<42 or frame[12:14]!=b'\x08\x00' or frame[23]!=17:continue
    off=14+(frame[14]&15)*4
    if len(frame)<off+8:continue
    src=socket.inet_ntoa(frame[26:30]);dst=socket.inet_ntoa(frame[30:34])
    sp,dp,length,_=struct.unpack('!HHHH',frame[off:off+8])
    f.write(f'{time.monotonic():.3f} {src}:{sp} > {dst}:{dp} len={length-8} tag={frame[off+8:off+9].hex()}\n');f.flush()
 threading.Thread(target=run,daemon=True).start()
 return sock

class Worker:
 def __init__(self,name,*,restart=False,relay=None):
  self.name=name;path=RUN/(name+'.json')
  if not restart:
   cfg={'host':f'198.18.0.{250+int(name[-1])}' if name.startswith('bootstrap') else '0.0.0.0','seed':secrets.token_hex(32),'bootstrap':[] if name.startswith('bootstrap') else [f'198.18.0.{n}:49737' for n in range(251,255)],'port':49737 if name.startswith('bootstrap') else 0,'ephemeral':not name.startswith('bootstrap') and MODE!='routed','data':str(RUN/('data-'+name))}
   if relay:cfg.update(relay)
   path.write_text(json.dumps(cfg));path.chmod(0o600)
  suffix='-restart-'+str(sum(w.name==name for w in workers)) if restart else ''
  self.log=open(RUN/(name+suffix+'.log'),'w');self.lines=queue.Queue()
  cmd=(['nsenter','--net=/run/netns/'+name,'--'] if name in ('a','b') else [])+[WORKER,'net::qualification_worker::namespace_peer','--exact','--ignored','--nocapture']
  self.proc=subprocess.Popen(cmd,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True,env={**os.environ,'CENTERAL_QA_CONFIG':str(path)})
  workers.append(self)
  def read():
   for line in self.proc.stdout:
    self.log.write(line);self.log.flush()
    pos=line.find('QA {')
    if pos>=0:
     try:self.lines.put(json.JSONDecoder().raw_decode(line[pos+3:])[0])
     except ValueError:print('QA_PROTOCOL_PARSE_ERROR',self.name,flush=True)
   self.lines.put({'worker_exit':self.proc.wait()})
  self.thread=threading.Thread(target=read,daemon=True);self.thread.start();self.ready=self.next(65);assert self.ready.get('ready'),self.ready
 def next(self,timeout=130):
  try:return self.lines.get(timeout=timeout)
  except queue.Empty:raise AssertionError(f'{self.name} response timeout; see worker log')
 def call(self,action,**args):
  self.proc.stdin.write(json.dumps({'action':action,**args})+'\n');self.proc.stdin.flush();r=self.next()
  if 'error' in r:raise RuntimeError(f'{self.name} {action}: {r["error"]}')
  if 'ok' not in r:raise RuntimeError(r)
  return r['ok']
 def req(self,op,**args):return self.call('request',request={'operation':op,**args})
 def close(self):
  if self.log.closed:return
  if self.proc.poll() is None:
   try:self.proc.stdin.write('{"action":"stop"}\n');self.proc.stdin.flush();self.proc.wait(timeout=5)
   except (OSError,subprocess.TimeoutExpired):self.proc.terminate();self.proc.wait(timeout=5)
  self.thread.join(timeout=2);self.log.close()
  text=Path(self.log.name).read_text()
  if self.proc.returncode!=0 or 'test result: ok. 1 passed;' not in text or '"complete":true' not in text:
   results.append({'case':'worker-completion-'+self.name,'passed':False,'exit_code':self.proc.returncode})
class Relay:
 def __init__(self):
  self.name='relay';self.log=open(RUN/'relay.log','w');self.lines=queue.Queue()
  root=Path(__file__).resolve().parents[1]
  script=root/'crates/peeroxide/tests/node/blind-relay-server.js'
  cmd=[os.environ.get('HOLEPUNCH_NODE','node'),str(script),'--host','198.18.0.250','--port','49738']
  for n in range(251,255):cmd+=['--bootstrap',f'198.18.0.{n}:49737']
  self.proc=subprocess.Popen(cmd,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
  workers.append(self)
  def read():
   for line in self.proc.stdout:
    self.log.write(line);self.log.flush()
    if line.startswith('{'):self.lines.put(json.loads(line))
  self.thread=threading.Thread(target=read,daemon=True);self.thread.start()
  self.ready=self.lines.get(timeout=45);assert self.ready.get('ready'),self.ready
 def close(self):
  if self.log.closed:return
  if self.proc.poll() is None:
   self.proc.terminate()
   try:self.proc.wait(timeout=8)
   except subprocess.TimeoutExpired:self.proc.kill();self.proc.wait()
  self.thread.join(timeout=2);self.log.close()

def until(check,label,seconds=45):
 end=time.monotonic()+seconds;last=None
 while time.monotonic()<end:
  try:
   last=check()
   if last:return last
  except (RuntimeError,KeyError) as e:last=str(e)
  time.sleep(.2)
 raise AssertionError(f'{label}: {last}')
class QualificationFailure(Exception): pass
def gate(name,fn):
 if os.environ.get('CENTERAL_QA_CASES') and name not in os.environ['CENTERAL_QA_CASES'].split(',') and name!='cross-network-account-connection':return True
 try:fn();results.append({'case':name,'passed':True});print('PASS',name,flush=True);return True
 except Exception as e:
  results.append({'case':name,'passed':False,'error':str(e)});print('FAIL',name,str(e),flush=True);traceback.print_exc()
  raise QualificationFailure(name) from e
 finally:(RUN/'results.json').write_text(json.dumps(results,indent=2)+'\n')
def configure(a,b):
 for w in(a,b):w.req('register_app',display_name='Network qualification',protocols=['qa'])
 a.req('connect',public_key=b.ready['key'],message='isolated qualification')
 req=until(lambda: next(iter(b.req('list_connection_requests').get('data',[])),None),'account invitation',60)
 b.req('respond_to_connection',request_id=req['id'],accept=True)
 until(lambda:b.ready['key'] in a.call('status')['peers'],'accepted A link')
 group=a.req('create_group',name='QA')['data']['id']
 a.req('add_group_member',group_id=group,public_key=b.ready['key'],role='member')
 for ident,kind in [('kv','key_value'),('drive','hyperdrive')]:
  a.req('register_resource',id=ident,display_name=ident,kind=kind,metadata={});a.req('share_resource',group_id=group,resource_id=ident)
 a.req('kv_put',resource_id='kv',key='initial',value=[1,2,3])
 until(lambda:b.req('kv_get',resource_id='kv',key='initial').get('data')==[1,2,3],'initial replicated value')
def transfer(a,b,phase):
 a.req('kv_put',resource_id='kv',key=phase,value=[4,5,6])
 until(lambda:b.req('kv_get',resource_id='kv',key=phase).get('data')==[4,5,6],phase+' convergence')
 started=time.monotonic()
 a.call('file_put',path='/'+phase,size=1024*1024,tag=19)
 submitted=time.monotonic()
 # Keep a generous functional bound around the ~13-second native UDX blackhole window plus reconnect/replay.
 timeout_seconds=int(os.environ.get('CENTERAL_QA_FILE_TIMEOUT','120'))
 until(lambda:b.call('file_check',path='/'+phase,size=1024*1024,tag=19),phase+' file integrity',timeout_seconds)
 visible=time.monotonic()
 timing={'file_put_seconds':submitted-started,'visibility_seconds_after_put':visible-submitted,'total_seconds':visible-started}
 (RUN/('file-transfer-'+phase+'.json')).write_text(json.dumps(timing,indent=2)+'\n')
 print('FILE_TRANSFER_TIMING',phase,timing,flush=True)
def tunnels(a,b):
 target={'type':'account','public_key':a.ready['key']}
 b.req('register_tunnel',id='echo',display_name='Echo',transport='tcp',host='127.0.0.1',port=b.ready['tcp_port'])
 b.req('set_tunnel_access',tunnel_id='echo',target=target,allowed=True)
 forward=a.req('open_local_tcp_forward',target={'type':'account','public_key':b.ready['key']},tunnel_id='echo')['data']
 assert a.call('tcp_roundtrip',port=forward['port'],size=2*1024*1024)['bytes']==2*1024*1024
 # The single-use forward closes automatically when tcp_roundtrip drops the socket.
 print('TCP_EXACT_BYTES',2*1024*1024,flush=True)
def duplex(a,b,disrupt=False):
 size=8*1024*1024
 forwards=[]
 for source,target in ((a,b),(b,a)):
  target.req('register_tunnel',id='duplex',display_name='Duplex',transport='tcp',host='127.0.0.1',port=target.ready['tcp_port'])
  target.req('set_tunnel_access',tunnel_id='duplex',target={'type':'account','public_key':source.ready['key']},allowed=True)
  forward=source.req('open_local_tcp_forward',target={'type':'account','public_key':target.ready['key']},tunnel_id='duplex')['data']
  forwards.append((source,forward))
 for source,forward in forwards:source.call('tcp_start',id='duplex',port=forward['port'],size=size,tag=17 if source.name=='a' else 93,paced=True)
 if disrupt:
  time.sleep(.4)
  assert all(source.call('tcp_pending',id='duplex') for source,_ in forwards), 'both transfers must still be active before loss'
  ns('nat1','nft','-f','-',input='table inet active_outage { chain forward { type filter hook forward priority -30; policy accept; ip protocol udp counter drop; } }\n')
  try:time.sleep(3)
  finally:
   (RUN/'active-outage-counters.txt').write_text(ns('nat1','nft','list','table','inet','active_outage'))
   ns('nat1','nft','delete','table','inet','active_outage')
 checks={};errors=[]
 if disrupt:(RUN/'active-after-restore-status.json').write_text(json.dumps({source.name:source.call('status') for source,_ in forwards},indent=2))
 for source,_ in forwards:
  try:checks[source.name]=source.call('tcp_finish',id='duplex')
  except RuntimeError as error:errors.append(str(error))
 if errors:
  (RUN/'active-or-duplex-failure-status.json').write_text(json.dumps({source.name:source.call('status') for source,_ in forwards},indent=2))
  raise AssertionError(errors)
 assert all(check['bytes']==size for check in checks.values()),checks
 (RUN/('duplex-active-outage.json' if disrupt else 'duplex-integrity.json')).write_text(json.dumps(checks,indent=2))
 for source,forward in forwards:
  def closed_events():
   events=source.req('poll_events',after_sequence=0,limit=1000)['data']
   states=[e['event'].get('status') for e in events if e['event'].get('id')==forward['session_id']]
   return events if all(state in states for state in ('requested','open','closed')) else None
  events=until(closed_events,'requested/open/closed session lifecycle')
  (RUN/('session-events-'+source.name+('-outage' if disrupt else '')+'.json')).write_text(json.dumps(events,indent=2))
 print('DUPLEX_EXACT_BYTES',size,'each-direction-per-tunnel',checks,flush=True)

def suspended(a,b,cycle=0):
 before={w.name:w.call('status') for w in(a,b)}
 a.call('suspend');b.call('suspend')
 try:
  until(lambda:not a.call('status')['peers'] and not b.call('status')['peers'],'suspend drops peers',8)
  a.req('kv_put',resource_id='kv',key='offline-a',value=[8,cycle])
  b.req('kv_put',resource_id='kv',key='offline-b',value=[9,cycle])
 finally:
  (RUN/f'suspended-status-{cycle}.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
  a.call('resume');b.call('resume')
 try:
  until(lambda:b.req('kv_get',resource_id='kv',key='offline-a').get('data')==[8,cycle] and a.req('kv_get',resource_id='kv',key='offline-b').get('data')==[9,cycle],'resume convergence',60)
 except Exception:
  (RUN/f'resume-failure-status-{cycle}.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
  raise
 (RUN/f'resumed-status-{cycle}.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
def outage(a,b,seconds):
 started=time.monotonic()
 ns('nat1','nft','-f','-',input='table inet outage { chain forward { type filter hook forward priority -30; policy accept; ip protocol udp counter drop; } }\n')
 try:
  a.req('kv_put',resource_id='kv',key='outage-a-'+str(seconds),value=[24])
  b.req('kv_put',resource_id='kv',key='outage-b-'+str(seconds),value=[42])
  time.sleep(seconds)
  (RUN/('outage-'+str(seconds)+'-rules.txt')).write_text(ns('nat1','nft','list','table','inet','outage'))
 finally:
  ns('nat1','nft','delete','table','inet','outage')
  (RUN/f'outage-{seconds}-duration.json').write_text(json.dumps({'minimum_seconds':seconds,'actual_blocked_seconds':time.monotonic()-started}))
 until(lambda:b.req('kv_get',resource_id='kv',key='outage-a-'+str(seconds)).get('data')==[24] and a.req('kv_get',resource_id='kv',key='outage-b-'+str(seconds)).get('data')==[42],'bidirectional outage recovery',120)

def handover(a,b):
 (RUN/'handover-before.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
 translated = MODE!='routed'
 cone_mapping = MODE=='cone' or os.environ.get('CENTERAL_QA_RELAY_CONE')=='1'
 if translated:
  (RUN/'handover-nat-before.txt').write_text(ns('nat1','nft','list','ruleset'))
  # A network handover gets a new upstream/NAT identity. Keeping the same
  # public address would make Linux conntrack preserve the old .2 endpoint,
  # which models an address rename behind one NAT rather than changing networks.
  ns('nat1','ip','addr','add','198.18.0.10/24','dev','wan')
  ns('nat1','ip','addr','del','198.18.0.1/24','dev','wan')
  if cone_mapping:
   ns('nat1','nft','flush','set','ip','qa','ports')
   ns('nat1','nft','flush','map','ip','qa','endpoints')
   ns('nat1','nft','flush','chain','ip','qa','nat')
   ns('nat1','nft','add','rule','ip','qa','nat','ip','saddr','10.70.1.0/24','oifname','wan','ip','protocol','udp','counter','snat','ip','to','198.18.0.10',':','udp','sport')
   ns('nat1','nft','add','rule','ip','qa','nat','ip','saddr','10.70.1.0/24','oifname','wan','counter','snat','to','198.18.0.10')
  if MODE=='relay':
   # Preserve the direct-path block after A's public address changes.
   ns('nat2','nft','add','rule','inet','blockdirect','forward','ip','daddr','198.18.0.10','counter','drop')
 ns('a','ip','addr','del','10.70.1.2/24','dev','eth0');ns('a','ip','addr','add','10.70.1.3/24','dev','eth0');ns('a','ip','route','replace','default','via','10.70.1.1')
 if translated:
  (RUN/'handover-nat-invalidated.txt').write_text(ns('nat1','nft','list','ruleset'))
 time.sleep(3)
 (RUN/'handover-after.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
 a.req('kv_put',resource_id='kv',key='handover',value=[4,5,6])
 try:
  until(lambda:b.req('kv_get',resource_id='kv',key='handover').get('data')==[4,5,6],'handover convergence',180)
 except Exception:
  (RUN/'handover-failure-status.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
  raise
 try:
  transfer(a,b,'handover-file')
 except Exception:
  (RUN/'handover-file-failure-status.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
  raise
def upgrade(a,b):
 assert MODE=='relay'
 before={w.name:w.call('status') for w in(a,b)}
 assert all(all(route['remote'].startswith('198.18.0.250:') for route in status['routes']) for status in before.values()),before
 for router in('nat1','nat2'):ns(router,'nft','delete','table','inet','blockdirect')
 def upgraded():
  after={w.name:w.call('status') for w in(a,b)}
  return after if all(status['routes'] and all(not route['remote'].startswith('198.18.0.250:') for route in status['routes']) for status in after.values()) else None
 after=until(upgraded,'relay to direct route upgrade',45)
 assert all(before[name]['connections']==after[name]['connections'] for name in before),'upgrade replaced encrypted session'
 (RUN/'relay-direct-upgrade.json').write_text(json.dumps({'before':before,'after':after},indent=2))
 duplex(a,b)

def bounded_cycles(a,b):
 snapshots=[]
 for cycle in range(1,7):
  suspended(a,b,cycle)
  # Existing resource handles are warm; a fresh real tunnel must work each cycle.
  tunnels(a,b)
  time.sleep(.3)
  snapshot={w.name:w.call('status') for w in(a,b)}
  for status in snapshot.values():
   assert len(status['peers'])==len(status['connections'])==len(status['routes'])==1,status
   assert status['tracked']<=2 and status['tasks']<=45,status
  snapshots.append(snapshot)
  (RUN/'repeated-recovery-resources.json').write_text(json.dumps(snapshots,indent=2))
 for name in ('a','b'):
  counts=[snapshot[name] for snapshot in snapshots]
  assert counts[-1]['tasks']<=counts[0]['tasks']+3,counts
  assert counts[-1]['fds']<=counts[0]['fds']+4,counts

def single_restart(a):
 global b
 before=a.call('status')
 b.close()
 stopped=time.monotonic()
 # Native UDX closes on RTO count 7: ~1s then six ~2s intervals. An idle
 # connection may first wait for the next encrypted keepalive to start that clock.
 until(lambda:not a.call('status')['peers'],'peer exit disconnect event',60)
 (RUN/'peer-exit-detection.json').write_text(json.dumps({'seconds':time.monotonic()-stopped,'upper_bound_seconds':60,'status':a.call('status')}))
 a.req('kv_put',resource_id='kv',key='peer-offline',value=[117])
 b=Worker('b',restart=True)
 until(lambda:b.req('kv_get',resource_id='kv',key='peer-offline').get('data')==[117],'one provider restart automatic replay',90)
 assert a.call('status')['connections'][0]['generation']!=before['connections'][0]['generation']
 tunnels(a,b)

def restarted(a,b):
 a.close();b.close();a=Worker('a',restart=True);b=Worker('b',restart=True)
 until(lambda:b.ready['key'] in a.call('status')['peers'],'automatic discovery after BOTH restart',35)
 transfer(a,b,'restart')
 tunnels(a,b)
try:
 setup();capture=capture_test_packets();boots=[Worker('bootstrap'+str(i)) for i in range(1,5)]
 relay=Relay() if MODE=='relay' else None
 relaycfg={'relay_key':relay.ready['publicKey'],'relay_address':'198.18.0.250:49738','force_relay':os.environ.get('CENTERAL_QA_FORCE_RELAY','0')=='1'} if relay else None
 a=Worker('a',relay=relaycfg);b=Worker('b',relay=relaycfg)
 if gate('cross-network-account-connection',lambda:configure(a,b)):
  (RUN/'connected-status.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
  if os.environ.get('CENTERAL_QA_UPGRADE')=='1':gate('relay-to-direct-upgrade',lambda:upgrade(a,b))
  gate('file-replication-integrity',lambda:transfer(a,b,'connected'))
  gate('tcp-tunnel-2MiB',lambda:tunnels(a,b))
  gate('simultaneous-8MiB-tcp-tunnels',lambda:duplex(a,b))
  gate('active-duplex-udp-outage',lambda:duplex(a,b,True))
  gate('suspend-offline-writes-resume',lambda:suspended(a,b))
  gate('six-recovery-cycles-resource-bounds',lambda:bounded_cycles(a,b))
  gate('one-provider-restart-and-replay',lambda:single_restart(a))
  gate('short-udp-outage-recovery',lambda:outage(a,b,3))
  gate('extended-udp-outage-recovery',lambda:outage(a,b,45))
  gate('automatic-local-address-handover',lambda:handover(a,b))
  gate('both-providers-restart-and-replay',lambda:restarted(a,b))
 if MODE!='routed':
  for router in('nat1','nat2'):(RUN/(router+'-counters.txt')).write_text(ns(router,'nft','list','ruleset'))
except QualificationFailure:pass
except Exception as e:results.append({'case':'infrastructure','passed':False,'error':str(e)});traceback.print_exc()
finally:
 for w in workers:
  if isinstance(w,Worker) and w.name in ('a','b') and w.proc.poll() is None:
   try:(RUN/(w.name+'-final-status.json')).write_text(json.dumps(w.call('status'),indent=2))
   except Exception:traceback.print_exc()
 if MODE!='routed':
  for router in ('nat1','nat2'):
   try:(RUN/(router+'-final-counters.txt')).write_text(ns(router,'nft','list','ruleset'))
   except Exception:traceback.print_exc()
 for w in reversed(workers):
  try:w.close()
  except Exception:traceback.print_exc()
 (RUN/'results.json').write_text(json.dumps(results,indent=2)+'\n')
 print('MATRIX_COMPLETE',MODE,json.dumps(results),flush=True)
sys.exit(0 if results and all(r['passed'] for r in results) else 1)
