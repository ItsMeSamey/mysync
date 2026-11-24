import test from 'node:test';
import assert from 'node:assert/strict';
import {initial, restore, receive, beginEdit, acknowledged, disconnected, retainRemote, validCell, checkAttach} from '../extension/model.mjs';
const account = 'a'.repeat(64), resource = 'b'.repeat(64);
const absent = {kind:'absent'}, cell = value => ({kind:'value',value});
const snapshot = (changes = {}) => ({account,resource,writable:true,cells:{theme:cell('dark'),density:absent,note:cell(null)},...changes});
const connected = () => receive(initial(),snapshot(),account);

test('initial reconciliation consumes remote values without inventing local writes', () => {
  const s = connected();
  assert.equal(s.cells.theme.value,'dark'); assert.equal(s.pending,null);
  assert.deepEqual(s.cells.note,cell(null)); assert.deepEqual(s.cells.density,absent);
});
test('remote updates never create outbound intent; per-key absent differs from JSON null', () => {
  let s = connected();
  s = receive(s,snapshot({cells:{theme:cell('light'),density:cell('compact'),note:absent}}),account);
  assert.equal(s.pending,null); assert.deepEqual(s.cells.note,absent);
  s = beginEdit(s,'note',cell(null));
  assert.deepEqual(s.pending.cell,cell(null)); assert.deepEqual(s.cells.note,absent);
  s = acknowledged(s,snapshot());
  assert.equal(s.pending,null); assert.deepEqual(s.cells.note,cell(null));
});
test('uncertain dispatch survives restart and equal-value reconciliation without replay credit', () => {
  const pending = beginEdit(connected(),'theme',cell('light'));
  const restarted = restore(JSON.parse(JSON.stringify(disconnected(pending))));
  assert.equal(restarted.status,'disconnected'); assert.deepEqual(restarted.pending,pending.pending);
  const read = receive(restarted,snapshot({cells:{theme:cell('light'),density:absent,note:cell(null)}}),account);
  assert.deepEqual(read.pending,pending.pending);
  assert.throws(() => beginEdit(read,'density',cell('compact')));
  const accepted = retainRemote(read);
  assert.equal(accepted.pending,null); assert.deepEqual(accepted.lastUnconfirmed,pending.pending);
});
test('late competing LWW value is retained after acknowledgement, not replaced by local intent', () => {
  const s = beginEdit(connected(),'theme',cell('light'));
  const settled = acknowledged(s,snapshot());
  assert.equal(settled.cells.theme.value,'dark'); assert.equal(settled.pending,null);
});
test('account/resource replacement and malformed state fail without changing original values', () => {
  const s = connected(), before = JSON.stringify(s);
  assert.throws(() => checkAttach(s,'c'.repeat(64)));
  assert.throws(() => receive(s,snapshot({resource:'c'.repeat(64)}),account));
  assert.throws(() => receive(s,snapshot({cells:{theme:cell('dark')}}),account));
  assert.throws(() => restore({...s,cells:{...s.cells,note:cell('x'.repeat(257))}}));
  assert.equal(JSON.stringify(s),before);
});
test('offline/read-only writes and arbitrary key/value escape are rejected', () => {
  assert.throws(() => beginEdit(disconnected(connected()),'theme',cell('light')));
  assert.throws(() => beginEdit({...connected(),writable:false},'theme',cell('light')));
  for (const [key,v] of [['other',cell('x')],['theme',cell(null)],['note',cell({request:'kv_put'})],['note',cell('\ud800')],['note',{kind:'absent',value:null}]]) {
    assert.equal(validCell(key,v),false); assert.throws(() => beginEdit(connected(),key,v));
  }
});
