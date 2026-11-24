"use strict";

const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { dirname, resolve } = require('node:path');
const { createHash } = require('node:crypto');
const { runInNewContext } = require('node:vm');
const bundlePath = process.env.CENTERAL_XTERM_BUNDLE
  ? resolve(process.env.CENTERAL_XTERM_BUNDLE)
  : require.resolve('../../main/assets/xterm/xterm.js');
assert.equal(createHash('sha256').update(readFileSync(bundlePath)).digest('hex'),
  'fa7dceda41a9b53fe8ac1c306e554dd093bbeb49087ca12cd64549a2dd3dccba');
global.self = globalThis;
const { Terminal } = require(bundlePath);
const preserveOutput = require(resolve(dirname(bundlePath), 'resize-output.js'));
const encodeKey = require('../../main/assets/xterm/terminal-key-encoder.js');
const page = readFileSync(require.resolve('../../main/assets/xterm/index.html'), 'utf8');
const constructorStart = page.indexOf('const terminal = new Terminal(');
const openStart = page.indexOf('terminal.open(', constructorStart);
const inputStart = page.indexOf('// The native editor owns keyboard/IME input.', openStart);
const inputEnd = page.indexOf('// END NATIVE INPUT BRIDGE', inputStart);
assert.ok(constructorStart >= 0 && openStart > constructorStart);
assert.ok(inputStart > openStart && inputEnd > inputStart);
const initialization = page.slice(constructorStart, openStart);
const inputScript = page.slice(inputStart, inputEnd);

// The actual bundled parser, public input/paste and event emitters run here.
// No browser or WebView is opened. One headless textarea fixture is installed
// solely because the shipped public paste method clears its DOM value.
// Explicit binary-event and Event-phase fixtures are not native-input proof.
async function withTerminal(protocol, check) {
  let terminal;
  let keyHandler;
  let binaryListener;
  let commitHook = () => {};
  const commits = [];
  const replies = [];
  const documentListeners = new Map();
  const rootListeners = new Map();
  const textarea = {
    readOnly: false, value: '', attributes: new Map(),
    setAttribute(name, value) { this.attributes.set(name, value); },
  };
  const root = {
    addEventListener(type, callback, capture) {
      assert.equal(capture, true);
      rootListeners.set(type, callback);
    },
  };
  const document = {
    getElementById(id) { assert.equal(id, 'terminal'); return root; },
    addEventListener(type, callback, capture) {
      assert.equal(capture, true);
      documentListeners.set(type, callback);
    },
  };
  const window = {};
  try {
    runInNewContext(initialization + '\n' + inputScript, {
      Terminal: class {
        constructor(options) {
          terminal = new Terminal({ ...options, cols: 80, rows: 24, scrollback: 100 });
          terminal._core.textarea = textarea; // Explicit unopened-DOM fixture only.
          const actualKeys = terminal.attachCustomKeyEventHandler.bind(terminal);
          terminal.attachCustomKeyEventHandler = callback => {
            keyHandler = callback;
            actualKeys(callback);
          };
          const actualBinary = terminal.onBinary;
          Object.defineProperty(terminal, 'onBinary', {
            value(callback) { binaryListener = callback; return actualBinary(callback); },
          });
          return terminal;
        }
      },
      centeralPreserveOutputOnResize: preserveOutput,
      centeralTerminalKey: encodeKey,
      CenteralTerminal: {
        protocol: () => protocol,
        commitInput(token, id, payload) {
          const item = { token, id, bytes: Buffer.from(payload, 'base64') };
          commits.push(item);
          commitHook(item);
        },
        replyInput(token, payload) { replies.push({ token, bytes: Buffer.from(payload, 'base64') }); },
      },
      document, window, TextEncoder,
      btoa: binary => Buffer.from(binary, 'binary').toString('base64'),
    });
    await check({
      terminal, window, textarea, commits, replies,
      keyHandler: () => keyHandler,
      write: text => new Promise(done => terminal.write(text, done)),
      emitBinary: text => binaryListener(text),
      capture(type, event) {
        assert.ok(documentListeners.has(type), 'document-level input capture is installed');
        documentListeners.get(type)(event);
      },
      rootEvent(type, event) { rootListeners.get(type)(event); },
      commitHook(callback) { commitHook = callback; },
    });
  } finally {
    terminal?.dispose();
  }
}

const key = (name, extra = {}) => ({
  type: 'key', key: name, keyCode: 0, shift: false, ctrl: false, alt: false, meta: false, repeat: false, ...extra,
});

test('only explicit PTY user leases admit well-formed actions with exact Long IDs',
  { timeout: 2000 }, async () => {
    for (const protocol of ['legacy', 'centeral.pty.v1']) {
      await withTerminal(protocol, async state => {
        const { window, commits } = state;
        assert.equal(window.centeralInput('ui', '1', { type: 'commit', text: 'a' }), false);
        assert.equal(window.centeralSetInputLease('ui'), protocol !== 'legacy');
        if (protocol === 'legacy') {
          assert.equal(window.centeralSetReplyLease('connection'), false);
          assert.equal(state.terminal.options.disableStdin, true);
          return;
        }
        for (const id of [0, 1, '', '0', '01', '-1', '1.0', '9223372036854775808']) {
          assert.equal(window.centeralInput('ui', id, { type: 'commit', text: 'a' }), false);
        }
        for (const action of [null, {}, { type: 'commit' }, { type: 'commit', text: '' }, { type: 'other', text: 'x' }]) {
          assert.equal(window.centeralInput('ui', '1', action), false);
        }
        assert.equal(window.centeralInput('other', '1', key('Enter')), false);
        assert.equal(commits.length, 0);
        assert.equal(window.centeralInput('ui', '9223372036854775807', key('Enter')), true);
        assert.equal(commits[0].id, '9223372036854775807');
        assert.deepEqual(commits[0].bytes, Buffer.from('\r'));
      });
    }
  });

test('actual public input preserves UTF-8 and emits one acknowledged native batch',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetInputLease('ui');
    const text = 'A\u03bb\u{1f642}\r';
    assert.equal(state.window.centeralInput('ui', '1', { type: 'commit', text }), true);
    assert.equal(state.commits.length, 1);
    assert.equal(state.commits[0].token, 'ui');
    assert.deepEqual(state.commits[0].bytes, Buffer.from(text));
    assert.equal(state.replies.length, 0);
  }));

test('actual public paste normalizes line endings and obeys bracketed-paste mode',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetInputLease('ui');
    assert.equal(state.window.centeralInput('ui', '1', { type: 'paste', text: 'a\nb\r\nc' }), true);
    assert.deepEqual(state.commits[0].bytes, Buffer.from('a\rb\rc'));
    await state.write('\x1b[?2004h');
    assert.equal(state.terminal.modes.bracketedPasteMode, true);
    assert.equal(state.window.centeralInput('ui', '2', { type: 'paste', text: '\u03bb\n' }), true);
    assert.deepEqual(state.commits[1].bytes, Buffer.from('\x1b[200~\u03bb\r\x1b[201~'));
    assert.equal(state.textarea.value, '');
    assert.equal(state.replies.length, 0);
  }));

test('keys use the public current xterm modes and unsupported local chords emit nothing',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetInputLease('ui');
    assert.equal(state.window.centeralInput('ui', '1', key('ArrowUp')), true);
    assert.deepEqual(state.commits[0].bytes, Buffer.from('\x1b[A'));
    await state.write('\x1b[?1h');
    assert.equal(state.terminal.modes.applicationCursorKeysMode, true);
    assert.equal(state.window.centeralInput('ui', '2', key('ArrowUp')), true);
    assert.deepEqual(state.commits[1].bytes, Buffer.from('\x1bOA'));
    for (const action of [key('Unsupported'), key('Insert', { shift: true }), key('c', { meta: true })]) {
      assert.equal(state.window.centeralInput('ui', '3', action), false);
    }
    assert.equal(state.commits.length, 2);
  }));

test('input size checks preserve whole batches and leave room for bracketed paste',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetInputLease('ui');
    await state.write('\x1b[?2004h');
    assert.equal(state.window.centeralInput('ui', '1', { type: 'paste', text: 'a'.repeat(65504) }), true);
    assert.equal(state.commits[0].bytes.length, 65516);
    assert.equal(state.window.centeralInput('ui', '2', { type: 'paste', text: 'a'.repeat(65505) }), false);
    assert.equal(state.window.centeralInput('ui', '3', { type: 'commit', text: '\u03bb'.repeat(32753) }), false);
    assert.equal(state.commits.length, 1);
  }));

test('explicit mixed-event fixture preserves binary bytes without per-event UTF-8 corruption',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetInputLease('ui');
    const actualInput = state.terminal.input.bind(state.terminal);
    state.terminal.input = text => {
      actualInput(text, true);
      state.emitBinary('\x00\x80\xff');
      actualInput('Z', true);
    };
    assert.equal(state.window.centeralInput('ui', '1', { type: 'commit', text: '\u03bb' }), true);
    assert.deepEqual(state.commits[0].bytes,
      Buffer.concat([Buffer.from('\u03bb'), Buffer.from([0, 128, 255]), Buffer.from('Z')]));
    assert.equal(state.commits.length, 1);
    state.terminal.input = text => { actualInput(text, true); state.emitBinary('\u0100'); };
    assert.equal(state.window.centeralInput('ui', '2', { type: 'commit', text: 'a' }), false);
    assert.equal(state.commits.length, 1);
    state.terminal.input = text => { actualInput(text, true); state.emitBinary('b'.repeat(65536)); };
    assert.equal(state.window.centeralInput('ui', '3', { type: 'commit', text: 'a' }), false);
    assert.equal(state.commits.length, 1);
  }));

test('lease retirement during emission rejects the complete batch without a native callback',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetInputLease('ui');
    const subscription = state.terminal.onData(() => state.window.centeralSetInputLease(null));
    try {
      assert.equal(state.window.centeralInput('ui', '1', { type: 'commit', text: 'a' }), false);
      assert.equal(state.commits.length, 0);
      assert.equal(state.terminal.options.disableStdin, true);
    } finally { subscription.dispose(); }
  }));

test('native callback exceptions propagate uncertainty instead of returning a safe rejection',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetInputLease('ui');
    state.commitHook(() => { throw new Error('native callback outcome unknown'); });
    assert.throws(() => state.window.centeralInput('ui', '1', { type: 'commit', text: 'a' }),
      /native callback outcome unknown/);
    assert.equal(state.commits.length, 1);
  }));

test('actual parser replies survive absent or retired UI leases but stop with the session lease',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    const { window, replies, commits } = state;
    assert.equal(window.centeralSetReplyLease('connection'), true);
    assert.equal(state.terminal.options.disableStdin, false);
    assert.equal(window.centeralInput('ui', '1', { type: 'commit', text: 'a' }), false);
    assert.equal(window.centeralInput('ui', '1', { type: 'paste', text: 'a' }), false);
    await state.write('\x1b[6n\x1b[c');
    assert.deepEqual(replies.map(value => [value.token, value.bytes.toString()]), [
      ['connection', '\x1b[1;1R'], ['connection', '\x1b[?1;2c'],
    ]);
    window.centeralSetInputLease('ui');
    window.centeralSetInputLease(null);
    await state.write('\x1b[6n');
    assert.equal(replies.length, 3);
    assert.equal(replies[2].token, 'connection');
    assert.equal(commits.length, 0);
    assert.equal(window.centeralSetReplyLease(null), true);
    assert.equal(state.terminal.options.disableStdin, true);
    await state.write('\x1b[6n');
    assert.equal(replies.length, 3);
  }));

test('document Event phases suppress DOM emissions across callback checkpoints and outside-root drags',
  { timeout: 2000 }, async () => withTerminal('centeral.pty.v1', async state => {
    state.window.centeralSetReplyLease('connection');
    const drag = { eventPhase: 1, target: { outsideOutputRoot: true } };
    state.capture('mousemove', drag);
    await Promise.resolve(); // Native callback cleanup may run this before target/bubble callbacks.
    drag.eventPhase = 3;
    state.terminal.input('mouse-output', true);
    state.emitBinary('\x80');
    assert.equal(state.replies.length, 0);
    const nested = { eventPhase: 2 };
    state.capture('focus', nested);
    nested.eventPhase = 0;
    state.terminal.input('outer-drag-still-active', true);
    assert.equal(state.replies.length, 0);
    drag.eventPhase = 0;
    await state.write('\x1b[6n');
    assert.equal(state.replies.length, 1);
    assert.deepEqual(state.replies[0].bytes, Buffer.from('\x1b[1;1R'));
    assert.equal(state.textarea.readOnly, true);
    assert.equal(state.textarea.attributes.get('inputmode'), 'none');
    assert.equal(state.keyHandler()({ key: 'ArrowUp' }), false);
    assert.equal(state.keyHandler()({ key: 'Tab' }), false);
    for (const type of ['paste', 'drop', 'beforeinput']) {
      let prevented = false;
      let stopped = false;
      state.rootEvent(type, {
        preventDefault() { prevented = true; },
        stopImmediatePropagation() { stopped = true; },
      });
      assert.equal(prevented && stopped, true);
    }
  }));

test('a missing or non-callable key encoder fails before page readiness or input admission',
  { timeout: 2000 }, () => {
    const scriptEnd = page.indexOf('</script>', inputEnd);
    assert.ok(scriptEnd > inputEnd);
    const startup = initialization + '\n' + page.slice(inputStart, scriptEnd);
    for (const protocol of ['legacy', 'centeral.pty.v1']) {
      for (const encoder of [undefined, {}]) {
        let terminal;
        const calls = [];
        const root = { addEventListener() {} };
        const context = {
          Terminal: class {
            constructor(options) {
              terminal = new Terminal({ ...options, cols: 80, rows: 24, scrollback: 100 });
              terminal._core.textarea = { setAttribute() {} }; // Same unopened-DOM fixture.
              return terminal;
            }
          },
          centeralPreserveOutputOnResize: preserveOutput,
          CenteralTerminal: {
            protocol: () => protocol,
            ready: () => calls.push('ready'),
            commitInput: () => calls.push('input'),
            replyInput: () => calls.push('reply'),
          },
          document: { getElementById: () => root },
          window: {}, TextEncoder,
        };
        if (encoder !== undefined) context.centeralTerminalKey = encoder;
        try {
          assert.throws(() => runInNewContext(startup, context),
            /Terminal key encoder could not initialize/);
          assert.deepEqual(calls, []);
          assert.equal(context.window.centeralInput, undefined);
          assert.equal(terminal.options.disableStdin, true);
        } finally { terminal?.dispose(); }
      }
    }
  });
