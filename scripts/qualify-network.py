#!/usr/bin/env python3
"""Private topology/application tests. Invoke through qualify-network.sh, not directly.

The namespace guard runs before creating interfaces. All subprocesses are
owned test peers; the private WAN has no outside default route.
Set CENTERAL_QA_ACCOUNT_DEVICE=1 with routed mode for the selected-device case.
That case seeds enrollment fixtures and exercises real connection/session traffic.
"""
import hashlib,json,os,queue,secrets,subprocess,sys,threading,time,traceback,socket,struct
from pathlib import Path
from qualify_network_process import Processes, worker_completed
OUT=Path(os.environ['CENTERAL_QA_DIR']); WORKER=(OUT/'worker-path.txt').read_text().strip()
MODE=os.environ.get('CENTERAL_QA_MODE','cone'); ACCOUNT_DEVICE=os.environ.get('CENTERAL_QA_ACCOUNT_DEVICE')=='1'; RUN=OUT/os.environ.get('CENTERAL_QA_RUN','matrix-'+MODE);RUN.mkdir(exist_ok=True)
assert os.readlink('/proc/self/ns/net')!=os.environ['CENTERAL_QA_HOST_NETNS']
results=[];workers=[]
processes=Processes(matrix_seconds=float(os.environ.get('CENTERAL_QA_MATRIX_TIMEOUT','1800')),cleanup_seconds=90,command_seconds=30)
def sh(*args,input=None):
 return processes.run(args,input=input)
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
class PacketHeaderCapture:
 """Bounded first-record sample; hashes/counts cover observed records, not all packets."""
 MAX_RECORDS=1024
 MAX_BYTES=128*1024
 CHECKPOINT_SECONDS=1.0
 def __init__(self,sock,directory):
  self.sock=sock;self.directory=directory;self.stop_requested=threading.Event()
  self.total_records=0;self.total_bytes=0;self.retained_records=0;self.retained_bytes=0
  self.observed_hash=hashlib.sha256();self.retained_hash=hashlib.sha256();self.error_type=None
  self.log=None
  try:
   self.log=(directory/'wan-udp-headers.log').open('wb')
   self.checkpoint('incomplete')
   self.thread=threading.Thread(target=self.run,daemon=True);self.thread.start()
  except Exception:
   if self.log is not None:self.log.close()
   self.sock.close();raise
 def checkpoint(self,status,*,flush=True):
  if flush:self.log.flush()
  record={'schema':'centeral-wan-header-capture-v1','status':status,
   'observed_records':self.total_records,'observed_bytes':self.total_bytes,
   'retained_records':self.retained_records,'retained_bytes':self.retained_bytes,
   'omitted_records':self.total_records-self.retained_records,'omitted_bytes':self.total_bytes-self.retained_bytes,
   'observed_record_stream_sha256':self.observed_hash.hexdigest(),'retained_file_sha256_at_checkpoint':self.retained_hash.hexdigest(),
   'max_records':self.MAX_RECORDS,'max_bytes':self.MAX_BYTES,'checkpoint_monotonic':time.monotonic(),
   'stop_requested':self.stop_requested.is_set(),'error_type':self.error_type,
   'coverage':'counts and hashes at checkpoint; observed records only; kernel packet completeness not asserted'}
  path=self.directory/'wan-udp-capture.json';pending=path.with_suffix('.json.pending')
  pending.write_text(json.dumps(record,sort_keys=True)+'\n');pending.replace(path)
 def observe(self,frame):
  if len(frame)<42 or frame[12:14]!=b'\x08\x00' or frame[23]!=17:return
  off=14+(frame[14]&15)*4
  if len(frame)<off+8:return
  src=socket.inet_ntoa(frame[26:30]);dst=socket.inet_ntoa(frame[30:34])
  sp,dp,length,_=struct.unpack('!HHHH',frame[off:off+8])
  raw=f'{time.monotonic():.3f} {src}:{sp} > {dst}:{dp} len={length-8} tag={frame[off+8:off+9].hex()}\n'.encode('ascii')
  self.total_records+=1;self.total_bytes+=len(raw);self.observed_hash.update(raw)
  if self.retained_records<self.MAX_RECORDS and self.retained_bytes+len(raw)<=self.MAX_BYTES:
   self.log.write(raw);self.retained_hash.update(raw);self.retained_records+=1;self.retained_bytes+=len(raw)
 def run(self):
  next_checkpoint=time.monotonic()+self.CHECKPOINT_SECONDS
  try:
   while not self.stop_requested.is_set():
    try:frame=self.sock.recv(65536)
    except socket.timeout:frame=None
    if frame is not None:self.observe(frame)
    if time.monotonic()>=next_checkpoint:
     self.checkpoint('incomplete');next_checkpoint=time.monotonic()+self.CHECKPOINT_SECONDS
  except Exception as error:self.error_type=type(error).__name__
  finally:
   try:self.sock.close()
   except Exception as error:self.error_type=type(error).__name__
   try:self.log.close()
   except Exception as error:self.error_type=type(error).__name__
   try:self.checkpoint('stopped' if self.stop_requested.is_set() and self.error_type is None else 'incomplete',flush=False)
   except Exception as error:self.error_type=type(error).__name__
 def close(self):
  self.stop_requested.set();self.thread.join(2)
  if self.thread.is_alive():raise RuntimeError('WAN header capture did not stop within two seconds')
  if self.error_type:raise RuntimeError('WAN header capture failed: '+self.error_type)

def capture_test_packets():
 sock=socket.socket(socket.AF_PACKET,socket.SOCK_RAW,socket.htons(3));sock.settimeout(.5)
 return PacketHeaderCapture(sock,RUN)

class Worker:
 def __init__(self,name,*,restart=False,relay=None,fixture=None,namespace=None):
  self.name=name;path=RUN/(name+'.json')
  if not restart:
   cfg={'host':f'198.18.0.{250+int(name[-1])}' if name.startswith('bootstrap') else '0.0.0.0','seed':secrets.token_hex(32),'bootstrap':[] if name.startswith('bootstrap') else [f'198.18.0.{n}:49737' for n in range(251,255)],'port':49737 if name.startswith('bootstrap') else 0,'ephemeral':not name.startswith('bootstrap') and MODE!='routed','data':str(RUN/('data-'+name))}
   if relay:cfg.update(relay)
   if fixture:cfg.update(fixture)
   path.write_text(json.dumps(cfg));path.chmod(0o600)
  suffix='-restart-'+str(sum(w.name==name for w in workers)) if restart else ''
  self.log=open(RUN/(name+suffix+'.log'),'w');self.lines=queue.Queue()
  namespace=namespace or (name if name in ('a','b') else None)
  cmd=(['nsenter','--net=/run/netns/'+namespace,'--'] if namespace else [])+[WORKER,'net::qualification_worker::namespace_peer','--exact','--ignored','--nocapture']
  self.owner=processes.spawn(cmd,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True,env={**os.environ,'CENTERAL_QA_CONFIG':str(path)})
  self.proc=self.owner.proc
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
  try:return processes.receive(self.lines,timeout)
  except TimeoutError:raise AssertionError(f'{self.name} response timeout; see worker log')
 def call(self,action,**args):
  processes.send(self.owner,json.dumps({'action':action,**args})+'\n');r=self.next()
  if 'error' in r:raise RuntimeError(f'{self.name} {action}: {r["error"]}')
  if 'ok' not in r:raise RuntimeError(r)
  return r['ok']
 def req(self,op,**args):return self.call('request',request={'operation':op,**args})
 def close(self):
  if self.log.closed:return
  if self.proc.poll() is None:
   try:processes.send(self.owner,'{"action":"stop"}\n',cleanup=True)
   except (OSError,TimeoutError):pass
  self.owner.finish(processes.cleanup_budget(),wait=30)
  self.thread.join(timeout=processes.cleanup_budget().remaining(2))
  if self.thread.is_alive():raise RuntimeError(f'{self.name} log reader did not join; log retained open')
  self.log.close()
  text=Path(self.log.name).read_text()
  if not worker_completed(text,self.proc.returncode):
   results.append({'case':'worker-completion-'+self.name,'passed':False,'exit_code':self.proc.returncode})
class Relay:
 def __init__(self):
  self.name='relay';self.log=open(RUN/'relay.log','w');self.lines=queue.Queue()
  root=Path(__file__).resolve().parents[1]
  script=root/'crates/peeroxide/tests/node/blind-relay-server.js'
  cmd=[os.environ.get('HOLEPUNCH_NODE','node'),str(script),'--host','198.18.0.250','--port','49738']
  for n in range(251,255):cmd+=['--bootstrap',f'198.18.0.{n}:49737']
  self.owner=processes.spawn(cmd,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
  self.proc=self.owner.proc
  workers.append(self)
  def read():
   for line in self.proc.stdout:
    self.log.write(line);self.log.flush()
    if line.startswith('{'):self.lines.put(json.loads(line))
  self.thread=threading.Thread(target=read,daemon=True);self.thread.start()
  self.ready=processes.receive(self.lines,45);assert self.ready.get('ready'),self.ready
 def close(self):
  if self.log.closed:return
  self.owner.finish(processes.cleanup_budget(),wait=0,terminate=8,kill=5)
  self.thread.join(timeout=processes.cleanup_budget().remaining(2))
  if self.thread.is_alive():raise RuntimeError('relay log reader did not join; log retained open')
  self.log.close()

def until(check,label,seconds=45):
 with processes.within(seconds):
  end=min(time.monotonic()+seconds,processes.budget().end);last=None
  while time.monotonic()<end:
   try:
    last=check()
    if last:return last
   except (RuntimeError,KeyError) as e:last=str(e)
   processes.sleep(.2)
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
def selected_account_device_tunnels(relaycfg):
 # Fixture credentials are isolated to this private WAN. Importing known device
 # records sets up enrollment; this scenario exercises real approval, signed
 # identity, session routing, ACLs and sockets, and makes no pairing claim.
 account_seed=secrets.token_hex(32);device_seeds=[secrets.token_hex(32),secrets.token_hex(32)]
 fixture={'account_seed':account_seed,'fixture_device_seeds':device_seeds,'tcp_port':43731,'tcp_identity_prefix':True}
 source=Worker('a',relay=relaycfg)
 first=Worker('b',relay=relaycfg,fixture={**fixture,'seed':device_seeds[0]})
 second=Worker('c',relay=relaycfg,fixture={**fixture,'seed':device_seeds[1]},namespace='nat2')
 peers=(first,second);account=first.ready['key']
 assert second.ready['key']==account and first.ready['device_id']!=second.ready['device_id']
 assert source.ready['key']!=account
 for worker in (source,*peers):
  worker.req('register_app',display_name='Network qualification',protocols=['qa'])
  current=[device['id'] for device in worker.req('list_devices')['data'] if device['current']]
  assert current==[worker.ready['device_id']],current
 # The two enrolled devices must establish their own normal authenticated link
 # so connection acceptance and the tunnel grant replicate through production.
 until(lambda:all(other.ready['device_id'] in worker.call('status')['peers'] for worker,other in ((first,second),(second,first))),'linked fixture device transport',60)
 source.req('connect',public_key=account,message='owned multi-device qualification')
 def invitation():
  for worker in peers:
   request=next((item for item in worker.req('list_connection_requests').get('data',[]) if item['public_key']==source.ready['key'] and item['incoming']),None)
   if request:return worker,request
 accepted_by,request=until(invitation,'remote account invitation',60)
 accepted_by.req('respond_to_connection',request_id=request['id'],accept=True)
 def connected(worker,public_key):
  return any(person['public_key']==public_key and person['status']=='connected' for person in worker.req('list_people').get('data',[]))
 until(lambda:connected(source,account) and all(connected(worker,source.ready['key']) for worker in peers),'approved account on both linked devices',60)
 device_ids={worker.ready['device_id'] for worker in peers}
 until(lambda:device_ids.issubset(set(source.call('status')['peers'])),'both remote device transports',60)
 first.req('register_tunnel',id='selected-device',display_name='Owned device marker',transport='tcp',host='127.0.0.1',port=43731)
 first.req('set_tunnel_access',tunnel_id='selected-device',target={'type':'account','public_key':source.ready['key']},allowed=True)
 def shared_tunnel(worker):
  return any(tunnel['id']=='selected-device' and tunnel['port']==43731 and {'type':'account','public_key':source.ready['key']} in tunnel['allowed'] for tunnel in worker.req('list_tunnels').get('data',[]))
 until(lambda:all(shared_tunnel(worker) for worker in peers),'replicated explicit tunnel grant',60)
 checks=[]
 # The former account-wide resolver chooses the smallest transport. Start with
 # the larger key, with both devices online and the same tunnel on each.
 ordered=sorted(peers,key=lambda worker:worker.ready['device_id'],reverse=True)
 for worker in ordered:
  device_id=worker.ready['device_id'];target={'type':'account_device','public_key':account,'device_id':device_id}
  assert device_ids.issubset(set(source.call('status')['peers']))
  forward=source.req('open_local_tcp_forward',target=target,tunnel_id='selected-device')['data']
  marker='centeral-qa-device:'+device_id+'\n'
  check=source.call('tcp_roundtrip',port=forward['port'],size=64*1024,tag=37,expect_prefix=marker)
  expected=bytes(((i*131)^(i>>8)^37)&255 for i in range(64*1024))
  assert check['bytes']==len(expected) and check['sha256']==hashlib.sha256(expected).hexdigest() and check['verified_prefix']==marker,check
  def lifecycle():
   events=source.req('poll_events',after_sequence=0,limit=1000)['data']
   selected=[event for event in events if event['event'].get('id')==forward['session_id']]
   states=[event['event'].get('status') for event in selected]
   return selected if all(state in states for state in ('requested','open','closed')) else None
  events=until(lifecycle,'selected-device requested/open/closed lifecycle')
  checks.append({'target':target,'session_id':forward['session_id'],'payload':check,'events':events})
  (RUN/'selected-account-device-tunnels.json').write_text(json.dumps({'first_selected_is_nonfirst':ordered[0].ready['device_id']==max(device_ids),'checks':checks},indent=2)+'\n')
 for worker in (source,*peers):(RUN/(worker.name+'-selected-device-status.json')).write_text(json.dumps(worker.call('status'),indent=2)+'\n')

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
 return forward['session_id']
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
  processes.sleep(.4)
  assert all(source.call('tcp_pending',id='duplex') for source,_ in forwards), 'both transfers must still be active before loss'
  ns('nat1','nft','-f','-',input='table inet active_outage { chain forward { type filter hook forward priority -30; policy accept; ip protocol udp counter drop; } }\n')
  try:processes.sleep(3)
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
  processes.sleep(seconds)
  (RUN/('outage-'+str(seconds)+'-rules.txt')).write_text(ns('nat1','nft','list','table','inet','outage'))
 finally:
  ns('nat1','nft','delete','table','inet','outage')
  (RUN/f'outage-{seconds}-duration.json').write_text(json.dumps({'minimum_seconds':seconds,'actual_blocked_seconds':time.monotonic()-started}))
 until(lambda:b.req('kv_get',resource_id='kv',key='outage-a-'+str(seconds)).get('data')==[24] and a.req('kv_get',resource_id='kv',key='outage-b-'+str(seconds)).get('data')==[42],'bidirectional outage recovery',120)

def renumber_upstream():
 # With promote_secondaries=0, deleting a primary address also deletes its
 # secondaries. Remove the old address before adding the new primary address.
 ns('nat1','ip','addr','del','198.18.0.1/24','dev','wan')
 ns('nat1','ip','addr','add','198.18.0.10/24','dev','wan')
 addresses=json.loads(ns('nat1','ip','-j','-4','addr','show','dev','wan'))
 routes=json.loads(ns('nat1','ip','-j','-4','route','show'))
 (RUN/'handover-wan-network.json').write_text(json.dumps({'addresses':addresses,'routes':routes},indent=2))
 current={address['local'] for interface in addresses for address in interface['addr_info']}
 assert '198.18.0.10' in current and '198.18.0.1' not in current,addresses
 assert any(route.get('dst')=='198.18.0.0/24' and route.get('dev')=='wan' and route.get('prefsrc')=='198.18.0.10' and route.get('scope')=='link' for route in routes),routes

def handover(a,b):
 (RUN/'handover-before.json').write_text(json.dumps({w.name:w.call('status') for w in(a,b)},indent=2))
 translated = MODE!='routed'
 cone_mapping = MODE=='cone' or os.environ.get('CENTERAL_QA_RELAY_CONE')=='1'
 if translated:
  (RUN/'handover-nat-before.txt').write_text(ns('nat1','nft','list','ruleset'))
  # A network handover gets a new upstream/NAT identity. Keeping the same
  # public address would make Linux conntrack preserve the old .2 endpoint,
  # which models an address rename behind one NAT rather than changing networks.
  renumber_upstream()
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
 processes.sleep(3)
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

def recovery_resource_snapshot(a,b,cycle,session_id):
 # An incoming connection can carry real traffic while the outgoing dial still
 # owns resources. Observe both endpoints and this particular tunnel together.
 trace=RUN/f'recovery-observations-{cycle}.jsonl'
 started=time.monotonic();previous=None
 try:
  with trace.open('x') as log, processes.within(120):
   while True:
    sessions={}
    for w in (a,b):
     row=w.req('get_session',session_id=session_id)['data']
     assert row['id']==session_id and row['status'] in ('open','closed'),(w.name,row['id'],row['status'])
     sessions[w.name]=row['status']
    snapshot={w.name:w.call('status') for w in (a,b)}
    log.write(json.dumps({'elapsed':time.monotonic()-started,'session_id':session_id,'sessions':sessions,'workers':snapshot})+'\n')
    log.flush()
    settled=True
    for w,other in ((a,b),(b,a)):
     s=snapshot[w.name];key=other.ready['device_id']
     assert s['tracked']==len(s['peer_details'])<=2 and s['tasks']<=45,s
     assert len(s['peers'])==len(s['connections'])==len(s['routes'])==1,s
     conn,=s['connections'];route,=s['routes']
     if (sessions[w.name]!='closed' or s['peers']!=[key] or conn['key']!=key or route['key']!=key
         or not route['connected'] or conn['closing'] or conn['queued']
         or not any(p['key']==key for p in s['peer_details'])
         or any(p['connecting'] or p['queued'] or p['waiting'] for p in s['peer_details'])):
      settled=False
    generations=tuple(snapshot[w.name]['connections'][0]['generation'] for w in (a,b))
    if settled and generations==previous:return snapshot
    previous=generations if settled else None
    processes.sleep(.2)
 except TimeoutError as error:
  raise AssertionError(f'cycle {cycle} did not reach comparable recovery state; see {trace.name}') from error

def bounded_cycles(a,b):
 snapshots=[]
 for cycle in range(1,7):
  suspended(a,b,cycle)
  # Existing resource handles are warm; a fresh real tunnel must work each cycle.
  session_id=tunnels(a,b)
  snapshot=recovery_resource_snapshot(a,b,cycle,session_id)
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
capture=None;capture_error=None
try:
 setup();capture=capture_test_packets();boots=[Worker('bootstrap'+str(i)) for i in range(1,5)]
 relay=Relay() if MODE=='relay' else None
 relaycfg={'relay_key':relay.ready['publicKey'],'relay_address':'198.18.0.250:49738','force_relay':os.environ.get('CENTERAL_QA_FORCE_RELAY','0')=='1'} if relay else None
 if ACCOUNT_DEVICE:
  gate('selected-account-device-tunnel',lambda:selected_account_device_tunnels(relaycfg))
 else:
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
 processes.begin_cleanup()
 try:
  processes.begin_diagnostics()
  for w in workers:
   if isinstance(w,Worker) and w.name in ('a','b','c') and w.proc.poll() is None:
    try:(RUN/(w.name+'-final-status.json')).write_text(json.dumps(w.call('status'),indent=2))
    except Exception:traceback.print_exc()
  if MODE!='routed':
   for router in ('nat1','nat2'):
    try:(RUN/(router+'-final-counters.txt')).write_text(ns(router,'nft','list','ruleset'))
    except Exception:traceback.print_exc()
 except Exception as error:
  results.append({'case':'cleanup-diagnostics','passed':False,'error':str(error)});traceback.print_exc()
 finally:
  processes.end_diagnostics()
  try:
   for w in reversed(workers):
    try:w.close()
    except Exception as error:
     results.append({'case':'worker-cleanup-'+w.name,'passed':False,'error':str(error)});traceback.print_exc()
  finally:
   unresolved=processes.close_all()
   if unresolved:results.append({'case':'owned-process-cleanup','passed':False,'owners':unresolved})
   try:(RUN/'owned-processes.json').write_text(json.dumps({'children':[child.record() for child in processes.children],'unresolved':unresolved},indent=2)+'\n')
   except Exception as error:
    results.append({'case':'owned-process-ledger','passed':False,'error':str(error)});traceback.print_exc()
 if capture is not None:
  try:capture.close()
  except Exception as error:capture_error=type(error).__name__;traceback.print_exc()
 (RUN/'results.json').write_text(json.dumps(results,indent=2)+'\n')
 print('MATRIX_COMPLETE',MODE,json.dumps(results),flush=True)
sys.exit(0 if capture_error is None and results and all(r['passed'] for r in results) else 1)
