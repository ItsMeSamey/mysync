import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';

let generation=0;
const cell=value=>({kind:'value',value});
const flush=()=>new Promise(resolve=>setImmediate(resolve));
async function harness({initialReadFails = false} = {}) {
 const html=await readFile(new URL('../extension/options.html',import.meta.url),'utf8');
 const nodes=new Map([...html.matchAll(/id="([^"]+)"/g)].map(([,id])=>[id,{value:'',textContent:'',disabled:false,hidden:false,events:{},append(child){child.parent=this;},scrollIntoView(options){this.scrollOptions=options;},addEventListener(kind,fn){this.events[kind]=fn;},emit(kind){this.events[kind]?.({preventDefault(){}});}}]));
 const status=nodes.get('status');
 const statusWrites=[];
 let statusText=status.textContent;
 Object.defineProperty(status,'textContent',{
  get:()=>statusText,
  set:value=>{statusText=value;statusWrites.push(value);},
 });
 let state={account:'a'.repeat(64),resource:'b'.repeat(64),status:'connected',writable:true,pending:null,cells:{theme:cell('dark'),density:{kind:'absent'},note:cell('remote')}};
 const calls=[],ticks=[];
 let rejectAction=null;
 let retainedReply=null;
 let stateReply=null;
 let failState=initialReadFails;
 const originalInterval=globalThis.setInterval;
 globalThis.setInterval=fn=>ticks.push(fn);
 globalThis.document={getElementById:id=>{assert(nodes.has(id),`missing real HTML node ${id}`);return nodes.get(id);},documentElement:{dataset:{}}};
 globalThis.chrome={runtime:{sendMessage:async msg=>{
  calls.push(structuredClone(msg));
  if(msg.action==='state' && failState)throw new Error('Fixture worker unavailable.');
  if(msg.action==='state' && stateReply) {
   const snapshot=structuredClone(state);
   const held=stateReply;stateReply=null;
   await held;return {ok:true,state:snapshot};
  }
  if(msg.action===rejectAction)return {ok:false,error:'Fixture action refused.'};
  if(msg.action==='edit') state={...state,cells:{...state.cells,[msg.key]:structuredClone(msg.cell)}};
  if(msg.action==='connect') state={...state,status:'connected',writable:true};
  if(msg.action==='retain_remote' && state.pending && msg.pendingId && state.pending.id===msg.pendingId) {
   state={...state,lastUnconfirmed:state.pending,pending:null};
   if(retainedReply) await retainedReply;
  }
  return {ok:true,state:structuredClone(state)};
 }}};
 await import(`../extension/options.mjs?isolated=${++generation}`);await flush();
 return {nodes,calls,ticks,statusWrites,reject:action=>{rejectAction=action;},holdRetain:reply=>{retainedReply=reply;},holdState:reply=>{stateReply=reply;},failState:value=>{failState=value;},setState:next=>{state=next;},getState:()=>state,close:()=>{globalThis.setInterval=originalInterval;}};
}
test('native controls emit explicit per-key saves; note null and removal remain distinct',async()=>{
 const h=await harness();try{
  assert.equal(h.nodes.get('theme').value,'dark');assert.equal(h.nodes.get('recovery').hidden,true);
  h.nodes.get('theme').value='light';h.nodes.get('theme').emit('change');
  assert.equal(h.calls.filter(x=>x.action==='edit').length,0);
  h.nodes.get('theme-form').emit('submit');await flush();
  assert.deepEqual(h.calls.find(x=>x.action==='edit'),{action:'edit',key:'theme',cell:cell('light')});
  h.nodes.get('note-mode').value='null';h.nodes.get('note-mode').emit('change');
  assert.equal(h.nodes.get('note-text').disabled,true);
  h.nodes.get('note-form').emit('submit');await flush();
  assert.deepEqual(h.calls.filter(x=>x.action==='edit').at(-1),{action:'edit',key:'note',cell:cell(null)});
  h.nodes.get('remove-note').emit('click');await flush();
  assert.deepEqual(h.calls.filter(x=>x.action==='edit').at(-1),{action:'edit',key:'note',cell:{kind:'absent'}});
  const count=h.calls.filter(x=>x.action==='edit').length;
  h.nodes.get('note-mode').value='text';h.nodes.get('note-mode').emit('change');
  h.nodes.get('note-text').value='x'.repeat(257);h.nodes.get('note-text').emit('input');
  h.nodes.get('note-form').emit('submit');await flush();
  assert.equal(h.calls.filter(x=>x.action==='edit').length,count);
  assert.match(h.nodes.get('error').textContent,/not been sent/);
  assert.equal(h.nodes.get('disconnect').disabled,false);
  assert.equal(h.nodes.get('error').parent,h.nodes.get('note-form'));
  assert.deepEqual(h.nodes.get('error').scrollOptions,{block:'nearest'});
 }finally{h.close();}
});
test('remote refresh preserves an unsaved note and shows recovery only for pending work',async()=>{
 const h=await harness();try{
  h.nodes.get('note-text').value='my unsaved text';h.nodes.get('note-text').emit('input');
  h.setState({...h.getState(),cells:{...h.getState().cells,note:cell('new remote')}});
  h.ticks[0]();await flush();
  assert.equal(h.nodes.get('note-text').value,'my unsaved text');
  assert.equal(h.nodes.get('note-preview').textContent,'new remote');
  assert.equal(h.calls.filter(x=>x.action==='edit').length,0);
  h.setState({...h.getState(),pending:{id:'uncertain-note',key:'note',cell:cell('uncertain')}});
  h.ticks[0]();await flush();
  assert.equal(h.nodes.get('recovery').hidden,false);assert.equal(h.nodes.get('save-note').disabled,true);
  h.nodes.get('retain').emit('click');await flush();
  assert.equal(h.nodes.get('recovery').hidden,true);
  assert.equal(h.calls.filter(x=>x.action==='edit').length,0);
 }finally{h.close();}
});

test('a stale Keep reply preserves the draft when another identical edit is pending',async()=>{
 const h=await harness();try{
  const old={id:'old-edit',key:'note',cell:cell('same')};
  const note=h.nodes.get('note-text');note.value='same';note.emit('input');
  h.setState({...h.getState(),pending:old});h.ticks[0]();await flush();
  h.setState({...h.getState(),lastUnconfirmed:old,pending:{...old,id:'new-edit'}});
  h.nodes.get('retain').emit('click');await flush();
  assert.deepEqual(h.calls.at(-1),{action:'retain_remote',pendingId:old.id});
  assert.equal(note.value,'same');
  assert.match(h.nodes.get('note-current').textContent,/unsaved choice/);
  assert.equal(h.nodes.get('recovery').hidden,false);
 }finally{h.close();}
});
test('a refused recovery action exposes its alert beside the action without discarding drafts',async()=>{
 const h=await harness();try{
  h.nodes.get('note-text').value='kept unsaved draft';h.nodes.get('note-text').emit('input');
  h.setState({...h.getState(),pending:{id:'uncertain-note',key:'note',cell:cell('uncertain')}});
  h.ticks[0]();await flush();
  h.reject('retain_remote');
  h.nodes.get('retain').emit('click');await flush();
  assert.equal(h.nodes.get('error').parent,h.nodes.get('recovery'));
  assert.equal(h.nodes.get('error').textContent,'Fixture action refused.');
  assert.deepEqual(h.nodes.get('error').scrollOptions,{block:'nearest'});
  assert.equal(h.nodes.get('note-text').value,'kept unsaved draft');
  assert.equal(h.nodes.get('recovery').hidden,false);
  assert.equal(h.nodes.get('retain').disabled,false);
  assert.equal(h.getState().status,'connected');
  assert.equal(h.calls.filter(x=>x.action==='edit').length,0);
 }finally{h.close();}
});


test('lost acknowledgement and Keep restore the saved value unless that draft changes during Keep',async()=>{
 for(const newerValue of [null,'newer draft','unconfirmed submission']) {
  const changeWhileKeeping=newerValue!==null;
  const h=await harness();try{
   const note=h.nodes.get('note-text');
   const theme=h.nodes.get('theme');
   theme.value='light';theme.emit('change');
   note.value='unconfirmed submission';note.emit('input');
   h.reject('edit');
   h.nodes.get('note-form').emit('submit');await flush();
   assert.deepEqual(h.calls.filter(x=>x.action==='edit'),[
    {action:'edit',key:'note',cell:cell('unconfirmed submission')},
   ]);
   h.setState({...h.getState(),status:'disconnected',writable:false,
    pending:{id:'retained-edit',key:'note',cell:cell('unconfirmed submission')},
    cells:{...h.getState().cells,note:cell('saved on reconnect')},
   });
   h.ticks[0]();await flush();
   h.nodes.get('connect-form').emit('submit');await flush();
   assert.equal(note.value,'unconfirmed submission');
   assert.equal(h.nodes.get('note-preview').textContent,'saved on reconnect');
   let release;
   if(changeWhileKeeping) h.holdRetain(new Promise(resolve=>{release=resolve;}));
   h.nodes.get('retain').emit('click');await flush();
   assert.deepEqual(h.calls.at(-1),{action:'retain_remote',pendingId:'retained-edit'});
   if(changeWhileKeeping) {
    note.value=newerValue;note.emit('input');
    release();await flush();
   }
   assert.equal(note.value,changeWhileKeeping ? newerValue : 'saved on reconnect');
   assert.equal(h.nodes.get('note-current').textContent.includes('unsaved choice'),changeWhileKeeping);
   assert.equal(theme.value,'light');
   assert.equal(h.nodes.get('recovery').hidden,true);
   assert.equal(h.calls.filter(x=>x.action==='edit').length,1);
  }finally{h.close();}
 }
});


test('provider loss on Save immediately shows retained intent and disables further writes',async()=>{
 const h=await harness();try{
  const note=h.nodes.get('note-text');note.value='unsaved local note';note.emit('input');
  let oldPoll;
  h.holdState(new Promise(resolve=>{oldPoll=resolve;}));
  h.ticks[0]();await flush();
  h.reject('edit');
  // The existing worker commits disconnected state and the exact pending edit
  // before returning a transport error. Model it without a periodic page poll.
  h.setState({...h.getState(),status:'disconnected',writable:false,
   pending:{id:'original-write',key:'note',cell:cell(note.value)},
  });
  h.nodes.get('note-form').emit('submit');await flush();
  assert.match(h.nodes.get('status').textContent,/^Disconnected\./);
  assert.equal(h.nodes.get('connect').disabled,false);
  assert.equal(h.nodes.get('save-note').disabled,true);
  assert.equal(h.nodes.get('remove-note').disabled,true);
  assert.equal(h.nodes.get('recovery').hidden,false);
  assert.equal(note.value,'unsaved local note');
  assert.equal(h.nodes.get('note-preview').textContent,'remote');
  assert.equal(h.nodes.get('error').parent,h.nodes.get('note-form'));
  oldPoll();await flush();
  assert.match(h.nodes.get('status').textContent,/^Disconnected\./);
  assert.equal(h.nodes.get('save-note').disabled,true);
  assert.deepEqual(h.calls.filter(m=>m.action!=='state'),[
   {action:'edit',key:'note',cell:cell('unsaved local note')},
  ]);
  h.reject(null);
  h.nodes.get('connect-form').emit('submit');await flush();
  assert.match(h.nodes.get('status').textContent,/^Connected\./);
  assert.equal(h.nodes.get('save-note').disabled,true);
  assert.equal(note.value,'unsaved local note');
  h.nodes.get('retain').emit('click');await flush();
  assert.equal(note.value,'remote');
  assert.equal(h.nodes.get('save-note').disabled,false);
  note.value='new explicit edit';note.emit('input');
  h.nodes.get('note-form').emit('submit');await flush();
  assert.equal(h.nodes.get('note-preview').textContent,'new explicit edit');
  assert.deepEqual(h.calls.filter(m=>m.action==='edit').map(m=>m.cell),[cell('unsaved local note'),cell('new explicit edit')]);
 }finally{h.close();}
});


test('a failed local check leaves connection unknown, last known values and draft intact',async()=>{
 const h=await harness();try{
  const note=h.nodes.get('note-text');note.value='draft during unknown status';note.emit('input');
  h.reject('edit');h.failState(true);
  h.nodes.get('note-form').emit('submit');await flush();
  assert.match(h.nodes.get('status').textContent,/^Connection status is unavailable/);
  for(const id of ['connect','disconnect','save-note','remove-note']) assert.equal(h.nodes.get(id).disabled,true,id);
  assert.equal(note.value,'draft during unknown status');
  assert.equal(h.nodes.get('note-preview').textContent,'remote');
  assert.equal(h.nodes.get('recovery').hidden,true);
  assert.equal(h.nodes.get('error').textContent,'Fixture action refused.');
  h.failState(false);h.ticks[0]();await flush();
  assert.match(h.nodes.get('status').textContent,/^Connected\./);
  assert.equal(h.nodes.get('save-note').disabled,false);
  assert.equal(note.value,'draft during unknown status');
  assert.equal(h.calls.filter(m=>m.action!=='state').length,1);
 }finally{h.close();}
});

test('an idle worker failure withdraws Save until a fresh settings read succeeds', async () => {
  const h = await harness();
  try {
    const note = h.nodes.get('note-text');
    note.value = 'unfinished note';
    note.emit('input');
    let finishEarlierRead;
    h.holdState(new Promise(resolve => { finishEarlierRead = resolve; }));
    h.ticks[0]();
    await flush();
    for (const failure of ['reject', 'no reply']) {
      h.failState(failure === 'no reply');
      h.reject(failure === 'reject' ? 'state' : null);
      h.ticks[0]();
      await flush();
      assert.match(h.nodes.get('status').textContent, /^Connection status is unavailable/);
      assert.equal(h.nodes.get('save-note').disabled, true);
      if (failure === 'reject') {
        finishEarlierRead();
        await flush();
        assert.equal(h.nodes.get('save-note').disabled, true);
      }
      assert.equal(note.value, 'unfinished note');
      assert.equal(h.nodes.get('note-preview').textContent, 'remote');
      h.failState(false);
      h.reject(null);
      h.ticks[0]();
      await flush();
      assert.match(h.nodes.get('status').textContent, /^Connected\./);
      assert.equal(h.nodes.get('save-note').disabled, false);
    }
    assert.deepEqual(h.calls.filter(message => message.action !== 'state'), []);
  } finally { h.close(); }
});

test('an initial worker outage shows no saved state until the first successful read', async () => {
  const h = await harness({initialReadFails: true});
  try {
    assert.equal(h.nodes.get('status').textContent, 'Connection status is unavailable.');
    assert.equal(h.nodes.get('connect').disabled, true);
    assert.equal(h.nodes.get('save-note').disabled, true);
    h.failState(false);
    h.ticks[0]();
    await flush();
    assert.match(h.nodes.get('status').textContent, /^Connected\./);
    assert.equal(h.nodes.get('error').textContent, '');
    assert.equal(h.nodes.get('note-preview').textContent, 'remote');
    assert.equal(h.nodes.get('save-note').disabled, false);
    assert.deepEqual(h.calls.filter(message => message.action !== 'state'), []);
  } finally { h.close(); }
});


test('connection status writes once per visible change and stays quiet on polls and typing', async () => {
  const h = await harness();
  try {
    const expected = ['Connected. Current settings are checked automatically.'];
    assert.deepEqual(h.statusWrites, expected);
    const poll = async () => { h.ticks[0](); await flush(); };
    await poll();
    await poll();
    const note = h.nodes.get('note-text');
    for (const draft of ['d', 'dr', 'draft']) {
      note.value = draft;
      note.emit('input');
    }
    assert.deepEqual(h.statusWrites, expected, 'stable polls and local typing leave the live region alone');

    const expectChange = async text => {
      expected.push(text);
      await poll();
      await poll();
      assert.deepEqual(h.statusWrites, expected);
    };
    h.setState({...h.getState(), writable: false});
    await expectChange('Connected with read-only access.');
    h.setState({...h.getState(), status: 'disconnected'});
    await expectChange('Disconnected. Saved values are shown; reconnect to check current settings.');
    h.failState(true);
    await expectChange('Connection status is unavailable. Last known settings are shown.');
    h.failState(false);
    h.setState({...h.getState(), status: 'connected', writable: true});
    await expectChange(expected[0]);
    assert.equal(note.value, 'draft');
    assert.deepEqual(h.calls.filter(message => message.action !== 'state'), []);
  } finally { h.close(); }
});
