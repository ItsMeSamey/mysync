import {initial, restore, checkAttach, receive, beginEdit, acknowledged, disconnected, retainRemote} from './model.mjs';

const HOST = 'com.smallthingz.centeral.reference_settings';
const STORE = 'referenceState';
let state = initial();
let port = null;
let timer = null;
let sequence = 0;
let generation = 0;
let jobs = 0;
const waits = new Map();
let tail = chrome.storage.local.get(STORE).then(async data => {
  const restored = restore(data[STORE]);
  if (restored.pending && restored.pending.id === undefined) {
    // Older installations saved the intent without an identity. Persist it before any tab sees it.
    await commit({...restored, pending: {...restored.pending, id: crypto.randomUUID()}});
  } else state = restored;
});
let startupError = null;
tail = tail.catch(error => { startupError = error.message; });

function serialized(work) {
  jobs++;
  const result = tail.then(() => {
    if (startupError) throw new Error(startupError);
    return work();
  });
  tail = result.catch(() => {}).finally(() => { jobs--; });
  return result;
}
async function commit(next) {
  // Persist pending intent before dispatch, and the acknowledgement before clearing it in memory.
  if (next.account !== null) await chrome.storage.local.set({[STORE]: next});
  state = next;
}
function closePort() {
  clearInterval(timer); timer = null;
  const closedGeneration = generation;
  const previous = port; port = null;
  for (const {reject, timeout} of waits.values()) {
    clearTimeout(timeout); reject(new Error(state.pending === null
      ? 'Connection closed before settings could be read. Reconnect explicitly.'
      : 'Connection closed; a pending write is unconfirmed.'));
  }
  waits.clear();
  previous?.disconnect();
  if (previous) void serialized(() => {
    if (generation === closedGeneration && port === null) return commit(disconnected(state));
  }).catch(() => {});
}
function openPort() {
  sequence = 0;
  generation++;
  const current = chrome.runtime.connectNative(HOST);
  port = current;
  current.onMessage.addListener(reply => {
    if (port !== current) return;
    const waiting = waits.get(reply?.id);
    if (!waiting || typeof reply.ok !== 'boolean') { closePort(); return; }
    clearTimeout(waiting.timeout); waits.delete(reply.id);
    if (reply.ok) waiting.resolve(reply.snapshot);
    else waiting.reject(new Error(`Host refused or could not confirm the operation (${typeof reply.code === 'string' ? reply.code : 'invalid_reply'}). Reconnect explicitly.`));
  });
  current.onDisconnect.addListener(() => {
    void chrome.runtime.lastError; // Consume browser error without logging endpoint or user data.
    if (port !== current) return;
    closePort();
  });
}
function request(command) {
  if (!port) return Promise.reject(new Error('Not connected.'));
  const id = ++sequence;
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => { closePort(); }, 20000);
    waits.set(id, {resolve, reject, timeout});
    try { port.postMessage({id, command}); }
    catch { closePort(); }
  });
}
async function refresh() {
  await commit(receive(state, await request({op: 'snapshot'}), state.account));
}
async function execute(message) {
  // Another options tab may have connected since this tab last read state.
  if (message.action === 'connect' && port !== null) {
    checkAttach(state, message.account);
    return state;
  }
  // A stale options tab can submit after a refresh has revoked write access.
  // Reject local validation failures before entering native connection recovery.
  const edit = message.action === 'edit' ? beginEdit(state, message.key, message.cell) : null;
  try {
    switch (message.action) {
      case 'state': return state;
      case 'connect': {
        checkAttach(state, message.account);
        openPort();
        const snapshot = await request({op: 'attach', account: message.account,
          expected_resource: state.resource});
        await commit(receive(state, snapshot, message.account));
        // Polling also reconciles missed/coalesced events; there is no new listener or detached Provider owner.
        timer = setInterval(() => {
          if (jobs || !port) return;
          void serialized(async () => {
            try { await refresh(); }
            catch { closePort(); await commit(disconnected(state)); }
          }).catch(() => {});
        }, 5000);
        break;
      }
      case 'refresh': await refresh(); break;
      case 'edit': {
        await commit(edit);
        const snapshot = await request({op: 'change', key: state.pending.key, cell: state.pending.cell});
        await commit(acknowledged(state, snapshot));
        break;
      }
      case 'retain_remote':
        // A different options page may already have resolved or replaced the displayed edit.
        if (!state.pending || state.pending.id !== message.pendingId) return state;
        // Fresh read first. Never infer that an equal value proves a lost write completed.
        await refresh(); await commit(retainRemote(state)); break;
      case 'disconnect': closePort(); await commit(disconnected(state)); break;
      default: throw new Error('Unsupported reference action.');
    }
    return state;
  } catch (error) {
    if (message.action !== 'state') { closePort(); await commit(disconnected(state)); }
    throw error;
  }
}
chrome.runtime.onMessage.addListener((message, sender, respond) => {
  if (sender.id !== chrome.runtime.id || sender.url !== chrome.runtime.getURL('options.html')) return false;
  serialized(() => execute(message)).then(value => respond({ok: true, state: value}),
    error => respond({ok: false, error: error.message}));
  return true;
});
chrome.action.onClicked.addListener(() => chrome.runtime.openOptionsPage());
