import {validCell} from './model.mjs';
const el = id => document.getElementById(id);
const keys = ['theme','density','note'];
const dirty = {theme:null,density:null,note:null};
let working = false;
let requestSequence = 0;
let lastHandledRequest = 0;
let latest = null;
let connectionUnavailable = false;
const valueOf = (cell,fallback) => cell.kind === 'value' ? cell.value : fallback;
const draftValue = key => key === 'note'
  ? (el('note-mode').value === 'null' ? null : el('note-text').value)
  : el(key).value;
function showStatus(text) {
  const status = el('status');
  if (status.textContent !== text) status.textContent = text;
}
function show(state) {
  latest = state;
  connectionUnavailable = false;
  if (state.account) el('account').value = state.account;
  showStatus(state.status === 'connected'
    ? (state.writable ? 'Connected. Current settings are checked automatically.' : 'Connected with read-only access.')
    : 'Disconnected. Saved values are shown; reconnect to check current settings.');
  document.documentElement.dataset.theme = valueOf(state.cells.theme,'system');
  document.documentElement.dataset.density = valueOf(state.cells.density,'comfortable');
  if (!dirty.theme) el('theme').value = valueOf(state.cells.theme,'system');
  if (!dirty.density) el('density').value = valueOf(state.cells.density,'comfortable');
  if (!dirty.note) {
    el('note-mode').value = state.cells.note.kind === 'value' && state.cells.note.value === null ? 'null' : 'text';
    el('note-text').value = valueOf(state.cells.note,'') ?? '';
  }
  for (const key of keys) {
    const cell = state.cells[key];
    const stored = cell.kind === 'absent' ? 'Not saved; using the default.'
      : key === 'note' ? (cell.value === null ? 'Saved as no note (null).' : 'A text note is saved.')
      : `Saved: ${cell.value}.`;
    el(`${key}-current`).textContent = `${stored}${dirty[key] ? ' You have an unsaved choice.' : ''}`;
  }
  el('note-preview').textContent = state.cells.note.kind === 'value' && state.cells.note.value !== null ? state.cells.note.value : '';
  el('identity').textContent = state.resource ? `Account: ${state.account}\nResource identity: ${state.resource}` : '';
  el('recovery').hidden = state.pending === null;
  el('pending').textContent = state.pending ? `The ${state.pending.key === 'density' ? 'spacing' : state.pending.key} edit was not confirmed. Its intent has been kept locally.` : '';
  controls();
}
function controls() {
  const editable = !connectionUnavailable && latest?.status === 'connected' && latest.writable && !latest.pending && !working;
  for (const key of keys) {
    el(`save-${key}`).disabled = !editable; el(`remove-${key}`).disabled = !editable;
  }
  el('theme').disabled = !editable; el('density').disabled = !editable;
  el('note-mode').disabled = !editable;
  el('note-text').disabled = !editable || el('note-mode').value === 'null';
  el('retain').disabled = working || connectionUnavailable || latest?.status !== 'connected' || !latest?.pending;
  el('connect').disabled = working || connectionUnavailable || latest?.status === 'connected';
  el('disconnect').disabled = working || connectionUnavailable || latest?.status !== 'connected';
  el('account').disabled = working || latest?.status === 'connected' || Boolean(latest?.account);
}
function showError(message, context) {
  const error = el('error');
  error.textContent = message;
  context.append(error);
  error.scrollIntoView({block:'nearest'});
}
function showConnectionUnavailable() {
  connectionUnavailable = true;
  const status = latest ? 'Connection status is unavailable. Last known settings are shown.'
    : 'Connection status is unavailable.';
  showStatus(status);
  controls();
}
async function action(message, clearDraft = null, context = el('connect-form'), retained = null) {
  if (working || connectionUnavailable && message.action !== 'state') return;
  const originalDraft = clearDraft ? dirty[clearDraft] : null;
  // Starting an action invalidates every state read issued before it.
  lastHandledRequest = ++requestSequence;
  working = true; controls(); el('error').textContent = '';
  try {
    const reply = await chrome.runtime.sendMessage(message);
    if (!reply?.ok) throw new Error(reply?.error || 'Reference background unavailable.');
    const kept = reply.state.lastUnconfirmed;
    if (clearDraft && dirty[clearDraft] === originalDraft && (!retained ||
      (!reply.state.pending && kept?.id === retained.id))) {
      dirty[clearDraft] = null;
    }
    show(reply.state);
  } catch (error) {
    if (message.action !== 'state') {
      // Read the worker's local state while the controls are still disabled.
      // An unsuccessful request may have disconnected and retained a pending edit.
      let snapshot;
      try { snapshot = await chrome.runtime.sendMessage({action:'state'}); } catch {}
      if (snapshot?.ok) show(snapshot.state);
      else showConnectionUnavailable();
      showError(error.message, context);
    } else showConnectionUnavailable();
  }
  finally { working = false; controls(); }
}
function changed(key) {
  // Every input gets a new identity, including edits back to an earlier value.
  dirty[key] = {};
  if (latest && !connectionUnavailable) show(latest);
}
el('connect-form').addEventListener('submit', event => {
  event.preventDefault(); void action({action:'connect',account:el('account').value.trim()});
});
el('disconnect').addEventListener('click', () => { void action({action:'disconnect'}); });
for (const key of ['theme','density']) {
  el(key).addEventListener('change', () => changed(key));
  el(`${key}-form`).addEventListener('submit', event => {
    event.preventDefault(); void action({action:'edit',key,cell:{kind:'value',value:el(key).value}},key,el(`${key}-form`));
  });
}
el('note-mode').addEventListener('change', () => changed('note'));
el('note-text').addEventListener('input', () => changed('note'));
el('note-form').addEventListener('submit', event => {
  event.preventDefault();
  const cell = {kind:'value',value:draftValue('note')};
  if (!validCell('note',cell)) {
    showError('Use a note of at most 256 valid characters. Your text has not been sent.', el('note-form'));
    return;
  }
  void action({action:'edit',key:'note',cell},'note',el('note-form'));
});
for (const key of keys) el(`remove-${key}`).addEventListener('click', () => {
  void action({action:'edit',key,cell:{kind:'absent'}},key,el(`${key}-form`));
});
el('retain').addEventListener('click', () => {
  const pending = latest?.pending;
  const matchesDraft = pending?.cell.kind === 'value' && dirty[pending.key] && draftValue(pending.key) === pending.cell.value;
  void action({action:'retain_remote',pendingId:pending?.id},matchesDraft ? pending.key : null,el('recovery'),pending);
});
void action({action:'state'});
setInterval(async () => {
  if (working) return;
  const request = ++requestSequence;
  let reply;
  try { reply = await chrome.runtime.sendMessage({action:'state'}); } catch {}
  if (request <= lastHandledRequest) return;
  lastHandledRequest = request;
  if (reply?.ok) show(reply.state);
  else showConnectionUnavailable();
},1000);
