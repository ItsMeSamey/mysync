/* Regressions against the actual pinned vendor modules.
 * Run with node --test terminal-ime-bundled.test.js from this proposal's after tree.
 * CENTERAL_XTERM_BASELINE overrides the pinned baseline fixture in this checkout.
 * CENTERAL_XTERM_PATCHED overrides ../../main/assets/xterm/xterm.js.
 * These tests replay recorded browser mutations; they do not emulate an Android IME
 * or establish browser/device behavior outside the captured sequence.
 */
'use strict';
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const BASELINE_SHA = '14903579ff54664cd72f8e8699e6961a6272c21863ec1c3b118cdc8af5d4a972';
const PATCHED_SHA = 'fa7dceda41a9b53fe8ac1c306e554dd093bbeb49087ca12cd64549a2dd3dccba';
const FIXTURE_SHA = 'bf61a91fd10b957da5bf533f6b9aebc5a8ca009d5c62cecde94da9a50aea91fa';
const REPORT_SHA = '4f1a515847e04da494c3b68e0ab2ca05b4643df5d264baf386d8e70c51951760';
const baselinePath = process.env.CENTERAL_XTERM_BASELINE || path.join(__dirname,
  'fixtures/xterm-before-ime17s.js');
const patchedPath = process.env.CENTERAL_XTERM_PATCHED || path.resolve(__dirname,
  '../../main/assets/xterm/xterm.js');
const fixturePath = path.join(__dirname, 'fixtures/gboard-cafe-17s.json');
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');

function readPinned(filename, hash) {
  const bytes = fs.readFileSync(filename);
  assert.equal(sha256(bytes), hash, 'Unexpected pinned artifact: ' + filename);
  return bytes;
}
const fixture = JSON.parse(readPinned(fixturePath, FIXTURE_SHA));
assert.equal(fixture.source.sha256, REPORT_SHA);
assert.equal(fixture.source.baselineBundleSha256, BASELINE_SHA);
assert.equal(fixture.records.length, 70);
assert.equal(fixture.source.stopReason, 'enter-settled');
const sourceByVersion = {
  baseline: readPinned(baselinePath, BASELINE_SHA).toString('utf8'),
  patched: readPinned(patchedPath, PATCHED_SHA).toString('utf8')
};

class ControlledTimers {
  constructor() { this.nextId = 1; this.now = 0; this.pending = new Map(); }
  setTimeout(callback, delay = 0, ...args) {
    const id = this.nextId++;
    this.pending.set(id, {id, due: this.now + delay, callback: () => callback(...args)});
    return id;
  }
  clearTimeout(id) { this.pending.delete(id); }
  callbacks() { return [...this.pending.values()].map(item => item.callback); }
  runNext() {
    const item = [...this.pending.values()].sort((a, b) => a.due - b.due || a.id - b.id)[0];
    if (!item) return false;
    this.pending.delete(item.id);
    this.now = item.due;
    item.callback();
    return true;
  }
  drain() {
    let count = 0;
    while (this.runNext()) assert.ok(++count < 100, 'Unexpected timer loop');
  }
}

// Only listener dispatch and textarea state are fake. xterm's handlers, helper,
// keyboard evaluator, clipboard code, and listener registration are the bundle's.
class FakeTarget {
  constructor() {
    this.listeners = new Map();
    this.value = '';
    this.selectionStart = this.selectionEnd = 0;
    this.selectionDirection = 'forward';
    this.style = {};
    this.classList = {add() {}, remove() {}, contains() { return false; }};
  }
  addEventListener(type, callback, options) {
    const capture = options === true || Boolean(options && options.capture);
    const entries = this.listeners.get(type) || [];
    entries.push({callback, capture});
    this.listeners.set(type, entries);
  }
  removeEventListener(type, callback, options) {
    const capture = options === true || Boolean(options && options.capture);
    this.listeners.set(type, (this.listeners.get(type) || []).filter(
      item => item.callback !== callback || item.capture !== capture));
  }
  dispatch(type, fields = {}) {
    const event = Object.assign({type, target: this, key: '', code: '', keyCode: 0,
      charCode: 0, which: 0, data: null, inputType: '', isComposing: false,
      composed: true, cancelable: true, defaultPrevented: false, cancelBubble: false,
      altKey: false, ctrlKey: false, shiftKey: false, metaKey: false,
      preventDefault() { if (this.cancelable) this.defaultPrevented = true; },
      stopPropagation() { this.cancelBubble = true; },
      getModifierState() { return false; }
    }, fields);
    const entries = [...(this.listeners.get(type) || [])];
    for (const capture of [true, false]) {
      if (!capture && event.cancelBubble) break;
      for (const item of entries) if (item.capture === capture) item.callback(event);
    }
    return event;
  }
  listenerCount() { return [...this.listeners.values()].reduce((n, items) => n + items.length, 0); }
}

function harness(version = 'patched', initialValue = '') {
  const timers = new ControlledTimers();
  const source = sourceByVersion[version];
  const marker = 'var s={};return(()=>{var e=s;';
  assert.equal(source.split(marker).length, 2, 'Exactly one test-only module exposure point');
  // One test-only insertion exposes the original webpack require. No production
  // method is replaced or transcribed, and the file on disk is never modified.
  const exposed = source.replace(marker,
    'globalThis.__testWebpackRequire=i;' + marker);
  const context = vm.createContext({
    module: {exports: {}}, exports: {}, queueMicrotask,
    navigator: {userAgent: 'Mozilla/5.0 (Linux; Android) Chrome/130',
      platform: 'Linux armv8l', language: 'en-US', maxTouchPoints: 5},
    document: {queryCommandSupported() { return false; }},
    setTimeout: timers.setTimeout.bind(timers), clearTimeout: timers.clearTimeout.bind(timers),
    console: {log() {}, warn() {}, error() {}}
  });
  context.window = context; // Browser platform checks use the same controlled globals.
  vm.runInContext(exposed, context, {filename: version + '-xterm.js', timeout: 1000, displayErrors: false});
  const requireVendor = context.__testWebpackRequire;
  assert.equal(typeof requireVendor, 'function');
  const {CompositionHelper} = requireVendor(3618);
  const {CoreBrowserTerminal} = requireVendor(1718);
  const textarea = new FakeTarget();
  const element = new FakeTarget();
  const output = [];
  const disposables = [];
  const options = {screenReaderMode: false, cancelEvents: false,
    scrollOnUserInput: false, macOptionIsMeta: false, ignoreBracketedPasteMode: false};
  const optionsService = {rawOptions: options};
  const buffer = {isCursorInViewport: false, ybase: 0, ydisp: 0, x: 0, y: 0};
  const bufferService = {buffer, cols: 80};
  const coreService = {decPrivateModes: {applicationCursorKeys: false,
    bracketedPasteMode: false, sendFocus: false},
    triggerDataEvent(data) { output.push(data); }};
  const compositionView = new FakeTarget();
  const renderService = {dimensions: {css: {cell: {width: 1, height: 1}}}};
  const helper = new CompositionHelper(textarea, compositionView,
    bufferService, optionsService, coreService, renderService);
  const core = Object.create(CoreBrowserTerminal.prototype);
  for (const [key, value] of Object.entries({options, buffer, rows: 24,
    onRender: () => ({dispose() {}})})) {
    Object.defineProperty(core, key, {value, configurable: true});
  }
  Object.assign(core, {textarea, element, screenElement: new FakeTarget(),
    optionsService, coreService, _bufferService: bufferService,
    _compositionHelper: helper, _keyDownHandled: false, _keyDownSeen: false,
    _keyPressHandled: false, _unprocessedDeadKey: false,
    browser: {isMac: false, isWindows: false},
    _onKey: {fire() {}}, _onBlur: {fire() {}},
    _register(value) { disposables.push(value); return value; },
    focus() {}, updateCursorStyle() {}, _showCursor() {}, refresh() {},
    scrollToBottom() {}, scrollLines() {}
  });
  // Calls the real _bindKeys and registers both real native paste listeners.
  core._initGlobal();
  const setValue = (value, start = value.length, end = start, direction = 'forward') => {
    textarea.value = value;
    textarea.selectionStart = start;
    textarea.selectionEnd = end;
    textarea.selectionDirection = direction;
  };
  setValue(initialValue);
  return {timers, core, helper, textarea, element, output, setValue,
    dispatch: (type, fields) => textarea.dispatch(type, fields),
    down229() { return textarea.dispatch('keydown', {key: 'Unidentified', keyCode: 229, which: 229}); },
    up229() { return textarea.dispatch('keyup', {key: 'Unidentified', keyCode: 229, which: 229}); },
    input(value, data, inputType = 'insertText', fields = {}) {
      setValue(value);
      return textarea.dispatch('input', Object.assign({data, inputType, cancelable: false}, fields));
    },
    dispose() { for (const disposable of disposables.splice(0).reverse()) disposable.dispose(); }
  };
}

const deferredRecords = new Set([10, 20, 30, 40, 58, 60, 70]);
function replayActual(version) {
  const h = harness(version);
  let previousOutputCount = 0;
  for (const row of fixture.records) {
    if (row.kind === 'start') h.setValue(row.value, row.selectionStart, row.selectionEnd, row.selectionDirection);
    if (row.kind === 'dom' && row.phase === 'ancestor-capture') {
      h.setValue(row.value, row.selectionStart, row.selectionEnd, row.selectionDirection);
      h.dispatch(row.type, {key: row.key, code: row.code, keyCode: row.keyCode,
        charCode: row.charCode, which: row.which, data: row.data,
        inputType: row.inputType, isComposing: row.isComposing, composed: row.composed,
        cancelable: row.cancelable, altKey: row.alt, ctrlKey: row.ctrl,
        shiftKey: row.shift, metaKey: row.meta, repeat: row.repeat});
    }
    if (row.kind === 'onData-after-existing-subscribers') {
      if (deferredRecords.has(row.n)) h.timers.runNext();
      if (version === 'baseline') {
        assert.equal(h.output.length, previousOutputCount + 1, 'Recorded emission n=' + row.n);
        assert.equal(h.output[h.output.length - 1], row.data, 'Recorded data n=' + row.n);
        previousOutputCount = h.output.length;
      }
    }
  }
  h.timers.drain();
  return h;
}

test('fixture contains all 70 actual records and no composition event', () => {
  assert.deepEqual(fixture.records.map(row => row.n), Array.from({length: 70}, (_, i) => i + 1));
  assert.ok(!fixture.records.some(row => row.kind === 'dom' && row.type.startsWith('composition')));
});
test('baseline bundle reproduces every observed emission, including late DEL', () => {
  const h = replayActual('baseline');
  assert.deepEqual(h.output, ['c', 'a', 'f', 'e', ' café', 'é', '\r', '\x7f']);
});
test('patched bundle replays actual deletion/insertion and Enter exactly once', () => {
  const h = replayActual('patched');
  assert.deepEqual(h.output, ['c', 'a', 'f', 'e', '\x7f', 'é', '\r']);
  assert.equal(h.timers.pending.size, 0);
});
test('input-only insertion remains available without keydown, including Unicode', () => {
  const h = harness();
  h.input('é', 'é');
  h.input('é😀', '😀');
  h.input('é😀e\u0301', 'e\u0301');
  assert.deepEqual(h.output, ['é', '😀', 'e\u0301']);
});
test('physical keydown plus input and uppercase keypress plus input emit once', () => {
  const lower = harness();
  const event = lower.dispatch('keydown', {key: 'a', keyCode: 65, which: 65});
  assert.equal(event.defaultPrevented, true);
  lower.input('a', 'a');
  lower.dispatch('keyup', {key: 'a', keyCode: 65, which: 65});
  assert.deepEqual(lower.output, ['a']);
  const upper = harness();
  upper.dispatch('keydown', {key: 'A', keyCode: 65, which: 65, shiftKey: true});
  upper.dispatch('keypress', {key: 'A', keyCode: 65, charCode: 65, which: 65, shiftKey: true});
  upper.input('A', 'A');
  upper.dispatch('keyup', {key: 'A', keyCode: 65, which: 65, shiftKey: true});
  assert.deepEqual(upper.output, ['A']);
});
test('soft Backspace is one DEL and exact ASCII suffix removal emits its count', () => {
  for (const [before, after, expected] of [['abc', 'ab', '\x7f'], ['abcdef', 'abc', '\x7f\x7f\x7f']]) {
    const h = harness('patched', before);
    h.down229();
    const stale = h.timers.callbacks();
    h.input(after, null, 'deleteContentBackward');
    h.up229();
    h.timers.drain();
    for (const callback of stale) callback();
    assert.deepEqual(h.output, [expected]);
  }
});
test('timer-first and input-first ownership both suppress repeat observation', () => {
  for (const timerFirst of [false, true]) {
    const h = harness();
    h.down229();
    const stale = h.timers.callbacks();
    h.setValue('é');
    if (timerFirst) assert.equal(h.timers.runNext(), true);
    h.input('é', 'é');
    h.up229();
    h.timers.drain();
    for (const callback of stale) callback();
    assert.deepEqual(h.output, ['é']);
  }
});
test('an unchanged early timer retains ownership until the later input', () => {
  const h = harness();
  h.down229();
  assert.equal(h.timers.runNext(), true);
  assert.deepEqual(h.output, []);
  h.input('a', 'a');
  h.up229();
  h.timers.drain();
  assert.deepEqual(h.output, ['a']);
});
test('multiple input events following one 229 preserve both insertions', () => {
  const h = harness();
  h.down229();
  h.input('a', 'a');
  h.input('ab', 'b');
  h.up229();
  h.timers.drain();
  assert.deepEqual(h.output, ['a', 'b']);
});
test('consecutive 229 observations settle earlier text before replacing its owner', () => {
  const h = harness();
  h.down229();
  const stale = h.timers.callbacks();
  h.setValue('a');
  h.down229();
  h.input('ab', 'b');
  h.up229();
  h.timers.drain();
  for (const callback of stale) callback();
  assert.deepEqual(h.output, ['a', 'b']);
});
test('pending text settles before Enter, Ctrl-C, physical Backspace and cursor movement', () => {
  for (const [key, keyCode, ctrlKey, result] of [
    ['Enter', 13, false, '\r'], ['c', 67, true, '\x03'],
    ['Backspace', 8, false, '\x7f'], ['ArrowLeft', 37, false, '\x1b[D']
  ]) {
    const h = harness();
    h.down229();
    const stale = h.timers.callbacks();
    h.setValue('x');
    h.dispatch('keydown', {key, keyCode, which: keyCode, ctrlKey});
    h.timers.drain();
    for (const callback of stale) callback();
    assert.deepEqual(h.output, ['x', result]);
  }
});
test('phantom 229 then Enter produces no deletion after CR', () => {
  const h = harness('patched', ' café');
  h.down229();
  const stale = h.timers.callbacks();
  h.up229();
  h.dispatch('keydown', {key: 'Enter', keyCode: 13, which: 13});
  h.timers.drain();
  for (const callback of stale) callback();
  assert.deepEqual(h.output, ['\r']);
});
test('composition takeover owns preedit and commits once after deferred completion', () => {
  const h = harness();
  h.down229();
  const stale = h.timers.callbacks();
  h.dispatch('compositionstart');
  h.input('café', 'café', 'insertCompositionText', {isComposing: true});
  h.dispatch('compositionupdate', {data: 'café'});
  h.timers.drain();
  assert.deepEqual(h.output, []);
  h.dispatch('compositionend', {data: 'café'});
  h.input('café', 'café', 'insertText');
  h.timers.drain();
  h.up229();
  for (const callback of stale) callback();
  assert.deepEqual(h.output, ['café']);
});
test('normal composition without 229 still commits its complete Unicode text', () => {
  const h = harness();
  h.dispatch('compositionstart');
  h.input('e\u0301😀', 'e\u0301😀', 'insertCompositionText', {isComposing: true});
  h.dispatch('compositionupdate', {data: 'e\u0301😀'});
  h.timers.drain();
  assert.deepEqual(h.output, []);
  h.dispatch('compositionend', {data: 'e\u0301😀'});
  h.timers.drain();
  assert.deepEqual(h.output, ['e\u0301😀']);
});
test('blur cancels pending observation before clearing the textarea', () => {
  const h = harness('patched', 'café');
  h.down229();
  const stale = h.timers.callbacks();
  h.core._handleTextAreaBlur();
  h.timers.drain();
  for (const callback of stale) callback();
  assert.equal(h.textarea.value, '');
  assert.deepEqual(h.output, []);
});
test('disposing real registered listeners cancels pending callback ownership', () => {
  const h = harness('patched', 'café');
  h.down229();
  const stale = h.timers.callbacks();
  h.dispose();
  h.setValue('');
  h.timers.drain();
  for (const callback of stale) callback();
  assert.equal(h.textarea.listenerCount(), 0);
  assert.equal(h.element.listenerCount(), 0);
  assert.deepEqual(h.output, []);
});
test('native paste settles pending text and leaves its input event unforwarded', () => {
  const h = harness();
  h.down229();
  const stale = h.timers.callbacks();
  h.setValue('x');
  h.dispatch('paste', {clipboardData: {getData(type) {
    assert.equal(type, 'text/plain'); return 'a\nb';
  }}});
  h.input('a\nb', null, 'insertFromPaste');
  h.timers.drain();
  for (const callback of stale) callback();
  assert.deepEqual(h.output, ['x', 'a\rb']);
});
test('public paste preserves bracketed-paste wrapping and newline normalization', () => {
  const h = harness();
  h.core.coreService.decPrivateModes.bracketedPasteMode = true;
  h.down229();
  h.setValue('x');
  h.core.paste('a\r\nb');
  h.timers.drain();
  assert.equal(h.textarea.value, '');
  assert.deepEqual(h.output, ['x', '\x1b[200~a\rb\x1b[201~']);
});

test('pending identity is advanced before a data listener reenters settlement', () => {
  const h = harness();
  const emit = h.core.coreService.triggerDataEvent;
  let reentered = false;
  h.core.coreService.triggerDataEvent = data => {
    emit(data);
    if (!reentered) { reentered = true; h.helper.flushTextareaChange(); }
  };
  h.down229();
  const stale = h.timers.callbacks();
  h.input('a', 'a');
  h.up229();
  h.timers.drain();
  for (const callback of stale) callback();
  assert.equal(reentered, true);
  assert.deepEqual(h.output, ['a']);
});
