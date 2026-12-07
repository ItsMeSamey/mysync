export const KEYS = Object.freeze(['theme', 'density', 'note']);
const own = (o, key) => Object.prototype.hasOwnProperty.call(o, key);
export const absent = () => ({kind: 'absent'});
export function validCell(key, cell) {
  if (!KEYS.includes(key) || !cell || typeof cell !== 'object' || Array.isArray(cell)) return false;
  if (cell.kind === 'absent') return Object.keys(cell).length === 1;
  if (cell.kind !== 'value' || Object.keys(cell).length !== 2 || !own(cell, 'value')) return false;
  const v = cell.value;
  if (key === 'theme') return ['system', 'light', 'dark'].includes(v);
  if (key === 'density') return ['comfortable', 'compact'].includes(v);
  return v === null || (typeof v === 'string' && [...v].length <= 256
    && [...v].every(c => c.codePointAt(0) < 0xd800 || c.codePointAt(0) > 0xdfff));
}
export function validAccount(account) { return typeof account === 'string' && /^[0-9a-f]{64}$/.test(account); }
export function initial() {
  return {version: 1, account: null, resource: null, cells: Object.fromEntries(KEYS.map(k => [k, absent()])),
    pending: null, lastUnconfirmed: null, writable: false, status: 'disconnected'};
}
export function restore(saved) {
  if (saved === undefined) return initial();
  if (!saved || saved.version !== 1 || !validAccount(saved.account) || !validAccount(saved.resource)
      || !saved.cells || Object.keys(saved.cells).length !== KEYS.length || !KEYS.every(k => validCell(k, saved.cells[k]))) {
    throw new Error('Saved reference settings need inspection; nothing was overwritten.');
  }
  for (const p of [saved.pending, saved.lastUnconfirmed]) {
    if (p !== null && (!p || !validCell(p.key, p.cell))) throw new Error('Saved pending edit is invalid; nothing was overwritten.');
    if (p && own(p, 'id') && (typeof p.id !== 'string' || !p.id)) throw new Error('Saved edit identity is invalid; nothing was overwritten.');
  }
  return {...saved, writable: false, status: 'disconnected'};
}
export function checkAttach(state, account) {
  if (!validAccount(account)) throw new Error('Enter the intended lowercase 64-hex public account ID.');
  if (state.account !== null && state.account !== account) throw new Error('Account replacement requires separate explicit migration; the original settings are retained.');
}
export function receive(state, snapshot, account) {
  checkAttach(state, account);
  if (!snapshot || snapshot.account !== account || !validAccount(snapshot.resource)
      || typeof snapshot.writable !== 'boolean' || !snapshot.cells
      || Object.keys(snapshot.cells).length !== KEYS.length || !KEYS.every(k => validCell(k, snapshot.cells[k]))) {
    throw new Error('Invalid settings snapshot; original local values are retained.');
  }
  if (state.resource !== null && state.resource !== snapshot.resource) throw new Error('Resource identity changed; original settings are retained.');
  return {...state, account, resource: snapshot.resource, cells: structuredClone(snapshot.cells),
    writable: snapshot.writable, status: 'connected'};
}
export function beginEdit(state, key, cell) {
  if (state.status !== 'connected' || !state.writable) throw new Error('Connect with current write access before editing.');
  if (state.pending !== null) throw new Error('Reconcile the previous unconfirmed edit first.');
  if (!validCell(key, cell)) throw new Error('Invalid reference setting.');
  return {...state, pending: {id: crypto.randomUUID(), key, cell: structuredClone(cell)}};
}
export function acknowledged(state, snapshot) {
  if (state.pending === null) throw new Error('No original edit is pending.');
  // The response proves the original write was acknowledged, not that no later writer won.
  return {...receive(state, snapshot, state.account), pending: null};
}
export function disconnected(state) { return {...state, status: 'disconnected', writable: false}; }
export function retainRemote(state) {
  if (state.status !== 'connected' || state.pending === null) throw new Error('Reconnect and read current values first.');
  return {...state, lastUnconfirmed: state.pending, pending: null};
}
