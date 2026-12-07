import test from 'node:test';
import assert from 'node:assert/strict';

const account = 'a'.repeat(64), resource = 'b'.repeat(64);
const cell = value => ({kind:'value',value});
const event = () => { const listeners=[]; return {addListener:f=>listeners.push(f), emit:(...args)=>listeners.forEach(f=>f(...args))}; };
let generation = 0;
async function harness(saved) {
  const data = saved ? {referenceState:structuredClone(saved)} : {};
  const sent = [], ports = [], ticks = [];
  let lost = false, failSave = false, blockSnapshot = false, disconnectOn = null;
  let storageWrites = 0, writable = true;
  let cells = {theme:cell('dark'),density:{kind:'absent'},note:cell(null)};
  const messages = event();
  const realInterval = globalThis.setInterval, realClear = globalThis.clearInterval;
  globalThis.setInterval = f => { const timer={f}; ticks.push(timer); return timer; };
  globalThis.clearInterval = t => { if(t) t.stopped=true; };
  globalThis.chrome = {
    storage:{local:{get:async()=>structuredClone(data),set:async x=>{storageWrites++;if(failSave) throw new Error('disk failure'); Object.assign(data,structuredClone(x));}}},
    action:{onClicked:event()},
    runtime:{id:'owned',getURL:p=>`chrome-extension://owned/${p}`,onMessage:messages,onDisconnect:event(),lastError:null,
      openOptionsPage:()=>{},connectNative:()=>{
        const port={onMessage:event(),onDisconnect:event(),disconnect:()=>{},postMessage:m=>{
          sent.push(structuredClone(m));
          if(m.command.op==='change') cells[m.command.key]=structuredClone(m.command.cell);
          if(lost && m.command.op==='change') { queueMicrotask(()=>port.onDisconnect.emit()); return; }
          if(m.command.op===disconnectOn) { queueMicrotask(()=>port.onDisconnect.emit()); return; }
          if(blockSnapshot && m.command.op==='snapshot') return;
          queueMicrotask(()=>port.onMessage.emit({id:m.id,ok:true,snapshot:{account,resource,writable,cells:structuredClone(cells)}}));
        }}; ports.push(port); return port;
      }},
  };
  await import(`../extension/background.mjs?isolated=${++generation}`);
  const call=(message,sender={id:'owned',url:'chrome-extension://owned/options.html'})=>new Promise(resolve=>messages.emit(message,sender,resolve));
  return {data,sent,ports,ticks,call,setLost:v=>{lost=v;},setFailSave:v=>{failSave=v;},setBlock:v=>{blockSnapshot=v;},
    setWritable:value=>{writable=value;},storageWrites:()=>storageWrites,setDisconnectOn:op=>{disconnectOn=op;}, remote:values=>{cells=structuredClone(values);},
    close:()=>{globalThis.setInterval=realInterval;globalThis.clearInterval=realClear;}};
}

test('actual worker attaches, persists before write, polls remote changes without echo, and deletes distinctly',async()=>{
 const h=await harness();try{
  assert.equal((await h.call({action:'connect',account})).ok,true);
  assert.equal(h.sent.length,1);
  assert.deepEqual(h.sent[0].command,{op:'attach',account,expected_resource:null});
  const oldPost=h.ports[0].postMessage;
  h.ports[0].postMessage=m=>{if(m.command.op==='change') assert.deepEqual(h.data.referenceState.pending.cell,m.command.cell);oldPost(m);};
  await h.call({action:'edit',key:'note',cell:cell(null)});
  assert.equal(h.data.referenceState.pending,null);
  await h.call({action:'edit',key:'note',cell:{kind:'absent'}});
  assert.deepEqual(h.data.referenceState.cells.note,{kind:'absent'});
  const writes=h.sent.filter(x=>x.command.op==='change').length;
  h.remote({theme:cell('light'),density:cell('compact'),note:cell('remote')});
  h.ticks.find(t=>!t.stopped).f();
  const read=await h.call({action:'state'});
  assert.equal(read.state.cells.note.value,'remote');
  assert.equal(h.sent.filter(x=>x.command.op==='change').length,writes);
  await h.call({action:'disconnect'});
 }finally{h.close();}
});
test('stale Connect from another options tab preserves the original attachment', async () => {
  const h = await harness();
  try {
    const [first, duplicate] = await Promise.all([
      h.call({action:'connect', account}),
      h.call({action:'connect', account}),
    ]);
    assert.equal(first.ok, true);
    const original = structuredClone(first.state);
    assert.deepEqual((await h.call({action:'state'})).state, original);
    assert.deepEqual(duplicate, first);

    const foreign = await h.call({action:'connect', account:'c'.repeat(64)});
    assert.deepEqual(foreign, {
      ok:false,
      error:'Account replacement requires separate explicit migration; the original settings are retained.',
    });
    assert.deepEqual((await h.call({action:'state'})).state, original);
    assert.equal(h.ports.length, 1);
    assert.equal(h.storageWrites(), 1);
    assert.deepEqual(h.sent.map(({command}) => command.op), ['attach']);

    h.remote({theme:cell('light'),density:cell('compact'),note:cell('remote')});
    const activeTimers = h.ticks.filter(timer => !timer.stopped);
    assert.equal(activeTimers.length, 1);
    activeTimers[0].f();
    const {state} = await h.call({action:'state'});
    assert.equal(state.account, account);
    assert.equal(state.resource, resource);
    assert.equal(state.status, 'connected');
    assert.deepEqual(state.cells.note, cell('remote'));
    assert.deepEqual(h.sent.map(({command}) => command.op), ['attach', 'snapshot']);
    await h.call({action:'disconnect'});
  } finally {
    h.close();
  }
});
test('lost write acknowledgement remains durable and reconnect never replays it',async()=>{
 const h=await harness();try{
  await h.call({action:'connect',account});h.setLost(true);
  const failed=await h.call({action:'edit',key:'theme',cell:cell('light')});
  assert.equal(failed.ok,false);assert.equal(h.data.referenceState.pending.cell.value,'light');
  assert.equal(failed.error,'Connection closed; a pending write is unconfirmed.');
  h.setLost(false);
  const unconfirmed=structuredClone(h.data.referenceState);
  h.setDisconnectOn('attach');
  const failedRead=await h.call({action:'connect',account});
  assert.equal(failedRead.ok,false);
  assert.equal(failedRead.error,'Connection closed; a pending write is unconfirmed.');
  assert.deepEqual(h.data.referenceState,unconfirmed);
  assert.equal(h.sent.filter(x=>x.command.op==='change').length,1);
  h.setDisconnectOn(null);
  const rebound=await h.call({action:'connect',account});
  assert.equal(rebound.ok,true);assert.notEqual(rebound.state.pending,null);
  assert.equal(h.sent.filter(x=>x.command.op==='change').length,1);
  const resolved=await h.call({action:'retain_remote',pendingId:rebound.state.pending.id});
  assert.equal(resolved.state.pending,null);assert.equal(resolved.state.lastUnconfirmed.cell.value,'light');
  assert.equal(h.sent.filter(x=>x.command.op==='change').length,1);
  await h.call({action:'disconnect'});
 }finally{h.close();}
});
test('a second tab keeping a resolved edit leaves the connection available',async()=>{
 const h=await harness();try{
  await h.call({action:'connect',account});h.setLost(true);
  await h.call({action:'edit',key:'note',cell:cell('local')});
  h.remote({theme:cell('dark'),density:{kind:'absent'},note:cell('peer')});
  const {state}=await h.call({action:'connect',account});
  const keep={action:'retain_remote',pendingId:state.pending.id};
  const first=await h.call(keep);
  assert.equal(first.state.cells.note.value,'peer');
  const sent=h.sent.length;
  const writes=h.storageWrites();
  const second=await h.call(keep);
  assert.deepEqual(second,first);
  assert.equal(h.storageWrites(),writes);
  assert.equal(h.sent.length,sent);
  assert.equal(h.sent.filter(m=>m.command.op==='change').length,1);
 }finally{h.close();}
});
test('a stale Keep cannot resolve a later identical unconfirmed edit',async()=>{
 const h=await harness();try{
  await h.call({action:'connect',account});h.setLost(true);
  const edit={action:'edit',key:'note',cell:cell(null)};
  await h.call(edit);
  const first=(await h.call({action:'connect',account})).state.pending;
  const stale={action:'retain_remote',pendingId:first.id};
  await h.call(stale);
  await h.call(edit);
  const {state}=await h.call({action:'connect',account});
  const sent=h.sent.length;
  const writes=h.storageWrites();
  for(const message of [stale,{action:'retain_remote'}]) {
   const reply=await h.call(message);
   assert.deepEqual(reply.state,state);
   assert.deepEqual(h.data.referenceState,state);
  }
  assert.notEqual(state.pending.id,first.id);
  assert.equal(h.storageWrites(),writes);
  assert.equal(h.sent.length,sent);
  assert.equal(h.sent.filter(m=>m.command.op==='change').length,2);
 }finally{h.close();}
});
test('legacy pending edits acquire a stable local identity on reconnect',async()=>{
 const pending={key:'note',cell:cell('legacy')};
 const saved={version:1,account,resource,cells:{theme:cell('dark'),density:{kind:'absent'},note:cell(null)},pending,lastUnconfirmed:null};
 let h=await harness(saved);try{
  const first=(await h.call({action:'state'})).state.pending;
  assert.equal(typeof first.id,'string');
  assert.deepEqual(first,{...pending,id:first.id});
  assert.deepEqual(h.data.referenceState.pending,first);
  assert.equal(h.storageWrites(),1);
  assert.equal(h.sent.length,0);
  assert.deepEqual((await h.call({action:'connect',account})).state.pending,first);
  h.setDisconnectOn('snapshot');
  assert.equal((await h.call({action:'retain_remote',pendingId:first.id})).ok,false);
  const persisted=structuredClone(h.data.referenceState);
  assert.deepEqual(persisted.pending,first);
  h.close();h=await harness(persisted);
  assert.deepEqual((await h.call({action:'connect',account})).state.pending,first);
  assert.equal((await h.call({action:'retain_remote',pendingId:first.id})).state.pending,null);
  assert.deepEqual(h.sent.map(m=>m.command.op),['attach','snapshot']);
  assert.equal(JSON.stringify(h.sent).includes(first.id),false);
 }finally{h.close();}
});
test('failed attach and snapshot reads do not invent a pending write or replace saved state',async()=>{
 const saved={version:1,account,resource,cells:{theme:cell('system'),density:{kind:'absent'},note:cell('retained')},
  pending:null,lastUnconfirmed:{key:'note',cell:cell('earlier unconfirmed')},writable:false,status:'disconnected'};
 for(const scenario of [{op:'attach'}, {op:'attach',saved}, {op:'snapshot',saved}]){
  const h=await harness(scenario.saved);try{
   if(scenario.op==='snapshot') assert.equal((await h.call({action:'connect',account})).ok,true);
   const before=structuredClone(h.data);
   const stateBefore=(await h.call({action:'state'})).state;
   h.setDisconnectOn(scenario.op);
   const failed=await h.call({action:scenario.op==='attach'?'connect':'refresh',account});
   assert.deepEqual(failed,{ok:false,error:'Connection closed before settings could be read. Reconnect explicitly.'});
   const stateAfter=(await h.call({action:'state'})).state;
   assert.deepEqual(stateAfter,{...stateBefore,status:'disconnected',writable:false});
   assert.deepEqual(h.data,before.referenceState
    ? {referenceState:{...before.referenceState,status:'disconnected',writable:false}} : before);
   assert.equal(h.sent.filter(x=>x.command.op==='change').length,0);
   assert.equal(stateAfter.pending,null);
  }finally{h.close();}
 }
});
test('failed pending-intent persistence prevents any mutation dispatch',async()=>{
 const h=await harness();try{
  await h.call({action:'connect',account});h.setFailSave(true);
  assert.equal((await h.call({action:'edit',key:'theme',cell:cell('light')})).ok,false);
  assert.equal(h.sent.filter(x=>x.command.op==='change').length,0);
 }finally{h.close();}
});
test('old queued disconnect cannot mark a successfully reconnected generation disconnected',async()=>{
 const h=await harness();try{
  await h.call({action:'connect',account});h.setBlock(true);
  const refresh=h.call({action:'refresh'});
  await new Promise(resolve=>setImmediate(resolve));
  const reconnect=h.call({action:'connect',account});
  h.setBlock(false);h.ports[0].onDisconnect.emit();
  assert.equal((await refresh).ok,false);assert.equal((await reconnect).ok,true);
  const current=await h.call({action:'state'});
  assert.equal(current.state.status,'connected');assert.equal(h.ports.length,2);
  await h.call({action:'disconnect'});
 }finally{h.close();}
});
test('unsolicited native frame closes idle session before accepting an edit',async()=>{
 const h=await harness();try{
  await h.call({action:'connect',account});
  h.ports[0].onMessage.emit({id:999,ok:true,snapshot:{}});
  const closed=await h.call({action:'state'});
  assert.equal(closed.state.status,'disconnected');
  assert.equal((await h.call({action:'edit',key:'theme',cell:cell('light')})).ok,false);
  assert.equal(h.sent.filter(x=>x.command.op==='change').length,0);
  assert.equal(h.data.referenceState.pending,null);
 }finally{h.close();}
});

test('a stale Save after downgrade keeps the read-only attachment receiving peer updates', async () => {
  const h = await harness();
  try {
    const initial = await h.call({action:'connect', account});
    assert.equal(initial.state.writable, true);
    h.setWritable(false);
    const refreshed = await h.call({action:'refresh'});
    assert.equal(refreshed.state.writable, false);
    const before = h.storageWrites();
    const rejected = await h.call({action:'edit', key:'note', cell:cell('stale draft')});
    assert.deepEqual(rejected, {ok:false, error:'Connect with current write access before editing.'});
    const after = await h.call({action:'state'});
    assert.equal(after.state.status, 'connected');
    assert.deepEqual(after.state, refreshed.state);
    assert.equal(h.storageWrites(), before);
    assert.deepEqual(h.data.referenceState, refreshed.state);
    h.remote({theme:cell('light'),density:{kind:'absent'},note:cell('new peer setting')});
    const timer = h.ticks.find(t => !t.stopped);
    assert.ok(timer);
    timer.f();
    const updated = await h.call({action:'state'});
    assert.equal(updated.state.cells.note.value, 'new peer setting');
    assert.equal(updated.state.writable, false);
    assert.deepEqual(h.sent.map(m => m.command.op), ['attach','snapshot','snapshot']);
    await h.call({action:'disconnect'});
  } finally { h.close(); }
});

test('native write succeeds once when saving its acknowledgement fails before worker restart', async () => {
  let worker = await harness();
  let applied = 0, failures = 0, remoteAfterChange, originalPending;
  try {
    assert.equal((await worker.call({action:'connect',account})).ok, true);
    const port = worker.ports[0];
    const post = port.postMessage;
    port.postMessage = message => {
      if (message.command.op === 'change') {
        originalPending = structuredClone(worker.data.referenceState.pending);
        assert.equal(typeof originalPending.id, 'string');
        assert.deepEqual(originalPending.cell, message.command.cell);
        applied++;
      }
      post(message);
    };
    const store = chrome.storage.local.set;
    chrome.storage.local.set = async update => {
      const next = update.referenceState;
      if (!failures && applied && next.pending === null && next.status === 'connected') {
        assert.deepEqual(next.cells.theme, cell('light'));
        remoteAfterChange = structuredClone(next.cells);
        failures++;
        throw new Error('injected acknowledgement storage failure');
      }
      return store(update);
    };
    const failed = await worker.call({action:'edit',key:'theme',cell:cell('light')});
    assert.deepEqual(failed, {ok:false,error:'injected acknowledgement storage failure'});
    assert.equal(failures, 1);
    assert.equal(applied, 1);
    const persisted = structuredClone(worker.data.referenceState);
    assert.equal(persisted.status, 'disconnected');
    assert.deepEqual(persisted.pending, originalPending);
    assert.deepEqual(persisted.cells.theme, cell('dark'));
    worker.close();
    worker = await harness(persisted);
    assert.deepEqual((await worker.call({action:'state'})).state.pending, originalPending);
    worker.remote(remoteAfterChange);
    const rebound = await worker.call({action:'connect',account});
    assert.equal(rebound.ok, true);
    assert.deepEqual(rebound.state.pending, originalPending);
    assert.deepEqual(rebound.state.cells, remoteAfterChange);
    // A later peer change wins before the user elects to retain the remote value.
    const latest = {...remoteAfterChange,theme:cell('system')};
    worker.remote(latest);
    const resolved = await worker.call({action:'retain_remote',pendingId:originalPending.id});
    assert.equal(resolved.ok, true);
    assert.equal(resolved.state.pending, null);
    assert.deepEqual(resolved.state.lastUnconfirmed, originalPending);
    assert.deepEqual(resolved.state.cells, latest);
    assert.deepEqual(worker.data.referenceState, resolved.state);
    // The harness applies each change once; attach/snapshot are reads.
    assert.equal(applied + worker.sent.filter(m => m.command.op === 'change').length, 1);
    assert.deepEqual(worker.sent.map(m => m.command.op), ['attach','snapshot']);
    await worker.call({action:'disconnect'});
  } finally { worker.close(); }
});
