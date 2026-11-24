"use strict";

const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { resolve } = require('node:path');
const { createHash } = require('node:crypto');
const { runInNewContext } = require('node:vm');
const readOutput = require('../../main/assets/xterm/output-reader.js');
const centeralPreserveOutputOnResize = require('../../main/assets/xterm/resize-output.js');

// The environment override lets the isolated proposal use the unchanged shipping
// bundle without copying it into this proposal. Applied source uses its sibling.
const bundlePath = process.env.CENTERAL_XTERM_BUNDLE
  ? resolve(process.env.CENTERAL_XTERM_BUNDLE)
  : require.resolve('../../main/assets/xterm/xterm.js');
assert.equal(createHash('sha256').update(readFileSync(bundlePath)).digest('hex'),
  'fa7dceda41a9b53fe8ac1c306e554dd093bbeb49087ca12cd64549a2dd3dccba');
global.self = globalThis;
const { Terminal } = require(bundlePath);

// Read the shipped options so resize regressions exercise the Android configuration.
const page = readFileSync(require.resolve('../../main/assets/xterm/index.html'), 'utf8');
assert.match(page, /<script src="resize-output\.js"><\/script>/);
const constructorStart = page.indexOf('const terminal = new Terminal(');
const openStart = page.indexOf('terminal.open(', constructorStart);
assert.ok(constructorStart >= 0 && openStart > constructorStart);
const initialization = page.slice(constructorStart, openStart);

async function withTerminal(options, check) {
  // Execute the actual constructor and adapter wiring from the shipping page.
  const { terminal, resizeOutput } = runInNewContext(`${initialization}\n({ terminal, resizeOutput })`, {
    Terminal: class {
      constructor(shippingOptions) {
        return new Terminal({ ...shippingOptions, cols: 40, rows: 8, scrollback: 100, ...options });
      }
    },
    centeralPreserveOutputOnResize,
  });
  const write = text => new Promise(resolveWrite => terminal.write(text, resolveWrite));
  try { await check(terminal, write, resizeOutput); }
  finally { terminal.dispose(); }
}

// These use the actual bundled parser/cell model. No browser/DOM is created;
// native focus, TalkBack and WebView callbacks still require device checks.
test('shipping 85-by-30 parser omits unwritten padding around two lines', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 85, rows: 30 }, async (terminal, write) => {
    await write('one\r\ntwo');
    assert.equal(terminal.buffer.active.getLine(1).getCell(3).getChars(), '');
    assert.equal(terminal.buffer.active.getLine(1).getCell(3).getWidth(), 1);
    const result = readOutput(terminal);
    assert.equal(result.text, 'one\ntwo');
    assert.equal(result.rowsRead, 30);
    assert.equal(result.truncated, false);
  });
});

test('shipping written trailing spaces survive separately from unwritten cells', { timeout: 2000 }, async () => {
  await withTerminal({}, async (terminal, write) => {
    await write('one  \r\ntwo ');
    assert.equal(terminal.buffer.active.getLine(0).getCell(4).getChars(), ' ');
    assert.equal(terminal.buffer.active.getLine(0).getCell(5).getChars(), '');
    assert.equal(readOutput(terminal).text, 'one  \ntwo ');
  });
});

test('shipping soft wraps join without deleting their written spacing', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 5, rows: 6 }, async (terminal, write) => {
    await write('abc  FG');
    assert.equal(terminal.buffer.active.getLine(1).isWrapped, true);
    assert.equal(readOutput(terminal).text, 'abc  FG');
  });
});

test('shipping cursor movement does not hide lower content or interior blank lines', { timeout: 2000 }, async () => {
  await withTerminal({}, async (terminal, write) => {
    await write('top\r\n\r\nbottom\x1b[1;1H');
    assert.equal(terminal.buffer.active.cursorY, 0);
    assert.equal(readOutput(terminal).text, 'top\n\nbottom');
  });
});

test('shipping wide and combining characters preserve their parsed text', { timeout: 2000 }, async () => {
  await withTerminal({}, async (terminal, write) => {
    await write('界😀e\u0301\r\nplain');
    assert.equal(readOutput(terminal).text, '界😀e\u0301\nplain');
  });
});

test('shipping alternate screen is read independently from retained normal output', { timeout: 2000 }, async () => {
  await withTerminal({}, async (terminal, write) => {
    await write('normal');
    await write('\x1b[?1049h\x1b[Halt\r\nscreen');
    const alternate = readOutput(terminal);
    assert.equal(alternate.bufferType, 'alternate');
    assert.equal(alternate.text, 'alt\nscreen');
    await write('\x1b[?1049l');
    assert.equal(readOutput(terminal).text, 'normal');
    assert.equal(readOutput(terminal).bufferType, 'normal');
  });
});

test('shipping overwrite and clear are reflected by the next snapshot', { timeout: 2000 }, async () => {
  await withTerminal({}, async (terminal, write) => {
    await write('progress: 10%');
    const before = readOutput(terminal);
    await write('\r\x1b[2Kdone');
    assert.equal(before.text, 'progress: 10%');
    assert.equal(readOutput(terminal).text, 'done');
    await write('\x1b[2J\x1b[H');
    assert.equal(readOutput(terminal).text, '');
  });
});

test('shipping resize reflow preserves the logical line in a fresh snapshot', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 6 }, async (terminal, write) => {
    await write('abcdefghij\r\n');
    assert.equal(readOutput(terminal).text, 'abcdefghij');
    terminal.resize(4, 6);
    assert.equal(readOutput(terminal).text, 'abcdefghij');
  });
});

test('shipping narrowing preserves unfinished output and subsequent bytes', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 6 }, async (terminal, write) => {
    await write('abcdefghij');
    assert.equal(readOutput(terminal).text, 'abcdefghij');
    terminal.resize(4, 6);
    assert.equal(readOutput(terminal).text, 'abcdefghij');
    await write('kl');
    assert.equal(readOutput(terminal).text, 'abcdefghijkl');
  });
});

test('shipping width round trip preserves an unfinished line and its cursor', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 6 }, async (terminal, write) => {
    await write('abcdefghij');
    terminal.resize(4, 6);
    terminal.resize(8, 6);
    assert.equal(readOutput(terminal).text, 'abcdefghij');
    await write('kl\r\nnext');
    assert.equal(readOutput(terminal).text, 'abcdefghijkl\nnext');
  });
});

for (const scenario of [
  { name: 'direct widening', cols: 6, rows: 6, nextCols: 12, text: 'abcdefghij', append: 'kl', expected: 'abcdefghijkl' },
  { name: 'pending wrap', cols: 6, rows: 6, nextCols: 4, text: 'abcdef', append: 'g', expected: 'abcdefg' },
  { name: 'wide and combining cells', cols: 6, rows: 6, nextCols: 4, text: 'ab界cde\u0301f😀gh', append: 'ij', expected: 'ab界cde\u0301f😀ghij' },
  { name: 'viewport bottom', cols: 6, rows: 2, nextCols: 4, text: 'first\r\nabcdefghij', append: 'kl', expected: 'first\nabcdefghijkl' },
  { name: 'cursor within a wrapped line', cols: 6, rows: 6, nextCols: 4, text: 'abcdefghij\x1b[3D', append: 'XY', expected: 'abcdefgXYj' },
  { name: 'carriage return after narrowing', cols: 6, rows: 6, nextCols: 4, text: 'abcdefghij', append: '\rZZ', expected: 'abcdefghZZ' },
  { name: 'virtual cursor tail on narrowing', cols: 12, rows: 6, nextCols: 4, text: 'hi\x1b[11G', append: 'Z', expected: 'hi        Z' },
  { name: 'virtual wrapped tail on widening', cols: 4, rows: 6, nextCols: 10, text: 'abcdefgh \b\x1b[X\x1b[4G', append: 'Z', expected: 'abcdefgh   Z' },
  { name: 'virtual exact-margin widening', cols: 6, rows: 1, nextCols: 10, text: 'abcdefg\x1b[5G', append: 'Z', expected: 'abcdefg   Z' },
  { name: 'wide-character edge padding', cols: 5, rows: 6, nextCols: 3, text: 'abcd界e', append: 'f', expected: 'abcd界ef' },
]) {
  test(`shipping resize preserves ${scenario.name}`, { timeout: 2000 }, async () => {
    await withTerminal({ cols: scenario.cols, rows: scenario.rows }, async (terminal, write) => {
      await write(scenario.text);
      terminal.resize(scenario.nextCols, scenario.rows);
      assert.equal(terminal.buffer.normal.length, terminal.buffer.normal.baseY + scenario.rows);
      assert.ok(terminal.buffer.normal.viewportY <= terminal.buffer.normal.baseY);
      await write(scenario.append);
      assert.equal(readOutput(terminal).text, scenario.expected);
    });
  });
}

test('shipping exact-margin widening removes obsolete wrapped rows', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 1 }, async (terminal, write) => {
    await write('abcdefghij');
    terminal.resize(10, 1);
    assert.equal(terminal.buffer.normal.length, 1);
    assert.equal(terminal.buffer.normal.baseY, 0);
    assert.equal(terminal.buffer.normal.cursorX, 10);
    await write('kl');
    assert.equal(readOutput(terminal).text, 'abcdefghijkl');
  });
});

test('shipping resize tracks a cursor after its logical group head is trimmed', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 2, scrollback: 2 }, async (terminal, write) => {
    await write('old1\r\nold2\r\nabcdefghij');
    terminal.resize(2, 2);
    assert.equal(readOutput(terminal).text, 'cdefghij');
    assert.equal(terminal.buffer.normal.length, terminal.buffer.normal.baseY + 2);
    await write('kl');
    assert.equal(readOutput(terminal).text, 'efghijkl');
  });
});

test('shipping alternate-screen resize preserves the saved normal cursor on return', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 6 }, async (terminal, write) => {
    await write('abcdefghij');
    await write('\x1b[?1049h\x1b[Halt');
    terminal.resize(4, 6);
    assert.equal(readOutput(terminal).bufferType, 'alternate');
    assert.equal(readOutput(terminal).text, 'alt');
    await write('\x1b[?1049lkl');
    assert.equal(readOutput(terminal).text, 'abcdefghijkl');
  });
});

test('shipping rotation preserves scrolled history and continuing output', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 2 }, async (terminal, write) => {
    await write('a\r\nb\r\nc\r\nabcdefghij');
    terminal.scrollToTop();
    terminal.resize(4, 3);
    assert.equal(terminal.buffer.normal.viewportY, 0);
    assert.equal(terminal.buffer.normal.length, terminal.buffer.normal.baseY + 3);
    await write('kl');
    assert.equal(readOutput(terminal).text, 'a\nb\nc\nabcdefghijkl');
  });
});

test('shipping narrowing preserves a cursor above later output', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 6, rows: 3 }, async (terminal, write) => {
    await write('prefix\r\nabcdefghij\r\ntail\x1b[2A\x1b[3G');
    terminal.scrollToTop();
    terminal.resize(4, 3);
    assert.equal(terminal.buffer.normal.length, terminal.buffer.normal.baseY + 3);
    assert.ok(terminal.buffer.normal.viewportY <= terminal.buffer.normal.baseY);
    await write('XY');
    assert.equal(readOutput(terminal).text, 'prefix\nabXYefghij\ntail');
  });
});

test('shipping adapter restores instance hooks when native reflow throws', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 12, rows: 6 }, async (terminal, write) => {
    await write('hi\x1b[11G');
    const buffer = terminal._core._bufferService.buffers.normal;
    const line = buffer.lines.get(buffer.ybase + buffer.y);
    const originalTrim = Object.getOwnPropertyDescriptor(line, 'getTrimmedLength');
    const originalReplace = Object.getOwnPropertyDescriptor(line, 'replaceCells');
    const failure = new Error('Owned regression reflow failure');
    const originalReflow = buffer._reflow;
    let listeners = 0;
    const onTrim = buffer.lines.onTrim;
    buffer.lines.onTrim = callback => {
      listeners++;
      const subscription = onTrim(callback);
      return { dispose() { listeners--; subscription.dispose(); } };
    };
    buffer._reflow = () => { throw failure; };
    try {
      assert.throws(() => terminal.resize(4, 6), error => error === failure);
      assert.equal(listeners, 0);
      assert.deepEqual(Object.getOwnPropertyDescriptor(line, 'getTrimmedLength'), originalTrim);
      assert.deepEqual(Object.getOwnPropertyDescriptor(line, 'replaceCells'), originalReplace);
      assert.throws(() => buffer._reflow(), error => error === failure);
    } finally {
      buffer._reflow = originalReflow;
      buffer.lines.onTrim = onTrim;
    }
  });
});

test('shipping narrowing retains meaningful wrapped output after a moved cursor', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 4, rows: 10 }, async (terminal, write, resizeOutput) => {
    const output = 'abcdefghijklmnopqrstuvwxyz123456789';
    await write(output + '\x1b[1;2H');
    assert.equal(readOutput(terminal).text, output);
    terminal.resize(2, 10);
    assert.equal(resizeOutput.pending, true);
    assert.equal(terminal.cols, 4);
    assert.equal(terminal.rows, 10);
    assert.equal(readOutput(terminal).text, output);
    await write('!');
    assert.equal(readOutput(terminal).text, 'a!cdefghijklmnopqrstuvwxyz123456789');
    await write('\x1b[9;4H');
    terminal.resize(2, 10);
    assert.equal(resizeOutput.pending, false);
    assert.equal(terminal.cols, 2);
    assert.equal(readOutput(terminal).text, 'a!cdefghijklmnopqrstuvwxyz123456789');
    await write('Z');
    assert.equal(readOutput(terminal).text, 'a!cdefghijklmnopqrstuvwxyz123456789Z');
  });
});

test('shipping height-only resize preserves pending wrap and meaningful later rows', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 4, rows: 6 }, async (terminal, write) => {
    await write('abcd');
    terminal.resize(4, 3);
    assert.equal(terminal.buffer.normal.cursorX, 4);
    await write('ef');
    assert.equal(readOutput(terminal).text, 'abcdef');
  });
});

test('shipping resize defers protected saved-cursor space until both cursors fit', { timeout: 2000 }, async () => {
  await withTerminal({ cols: 12, rows: 1 }, async (terminal, write, resizeOutput) => {
    await write('hi\x1b[11G\x1b7\r');
    terminal.resize(4, 1);
    assert.equal(resizeOutput.pending, true);
    assert.equal(terminal.cols, 12);
    assert.equal(readOutput(terminal).text, 'hi');
    await write('H');
    assert.equal(readOutput(terminal).text, 'Hi');
    terminal.resize(4, 3);
    assert.equal(resizeOutput.pending, false);
    assert.equal(terminal.cols, 4);
    await write('\x1b8Z');
    assert.equal(readOutput(terminal).text, 'Hi        Z');
  });
});

// Run the shipping page orchestration with the real parser/adapter. Only browser
// geometry, animation frames and the Android callback bridge are simulated.
async function withPage(options, check) {
  let terminal;
  let keyHandler;
  let nextFrame = 0;
  const frames = new Map();
  const events = new Map();
  const properties = new Map();
  const classes = new Map();
  const writes = [];
  const acknowledgments = [];
  let acknowledged;
  const container = {
    clientWidth: options.cols * 10 + 20,
    clientHeight: options.rows * 20 + 24,
    style: { setProperty(name, value) { properties.set(name, value); } },
    classList: { toggle(name, enabled) { classes.set(name, enabled); } },
    querySelector: () => ({ getBoundingClientRect: () => ({ width: terminal.cols * 10, height: terminal.rows * 20 }) }),
  };
  const window = { innerHeight: 1000, addEventListener(name, handler) { events.set(name, handler); } };
  const script = page.match(/<script>\s*([\s\S]*?)<\/script>/)[1];
  const exposed = runInNewContext(`${script}\n({ resizeOutput })`, {
    Terminal: class {
      constructor(shippingOptions) {
        terminal = new Terminal({ ...shippingOptions, ...options });
        const textarea = { attributes: new Map(), setAttribute(name, value) { this.attributes.set(name, value); } };
        Object.defineProperty(terminal, 'textarea', { value: textarea });
        terminal.open = () => {};
        const attachKeyHandler = terminal.attachCustomKeyEventHandler;
        terminal.attachCustomKeyEventHandler = function (handler) {
          keyHandler = handler;
          return attachKeyHandler.call(this, handler);
        };
        const write = terminal.write;
        terminal.write = function (bytes, callback) {
          writes.push(bytes);
          return write.call(this, bytes, callback);
        };
        return terminal;
      }
    },
    centeralPreserveOutputOnResize,
    document: { getElementById: () => container, documentElement: { style: {} }, fonts: { ready: { then() {} } } },
    window,
    ResizeObserver: class { observe() {} },
    requestAnimationFrame(callback) { frames.set(++nextFrame, callback); return nextFrame; },
    atob: value => Buffer.from(value, 'base64').toString('binary'),
    CenteralTerminal: {
      ready() {},
      consumed(sequence) { acknowledgments.push(sequence); acknowledged?.(); },
    },
  });
  const harness = {
    terminal, ...exposed, frames, properties, classes, writes, acknowledgments, keyHandler,
    write: text => new Promise(done => terminal.write(text, done)),
    resize(cols, rows) {
      container.clientWidth = cols * 10 + 20;
      container.clientHeight = rows * 20 + 24;
      events.get('resize')();
    },
    frame() {
      const pending = [...frames.values()];
      frames.clear();
      for (const callback of pending) callback();
    },
    receive(bytes, sequence) {
      return new Promise(done => {
        acknowledged = done;
        window.centeralReceive(Buffer.from(bytes).toString('base64'), sequence);
      });
    },
  };
  try { await check(harness); }
  finally { terminal.dispose(); }
}

test('shipping page clears deferred fit on return and acknowledges bytes before fitting', { timeout: 2000 }, async () => {
  await withPage({ cols: 4, rows: 10 }, async h => {
    h.frame();
    await h.write('abcdefghijklmnopqrstuvwxyz123456789\x1b[1;2H');
    h.resize(2, 10);
    h.frame();
    assert.equal(h.resizeOutput.pending, true);
    assert.equal(h.classes.get('resize-deferred'), true);
    assert.equal(h.properties.get('--retained-width'), '40px');
    assert.equal(h.properties.get('--retained-height'), '200px');
    await h.receive([33], 7);
    assert.deepEqual([...h.writes.at(-1)], [33]);
    assert.deepEqual(h.acknowledgments, [7]);
    assert.equal(h.frames.size, 1);
    assert.equal(h.resizeOutput.pending, true);
    h.resize(4, 10);
    assert.equal(h.frames.size, 1);
    h.frame();
    assert.equal(h.resizeOutput.pending, false);
    assert.equal(h.classes.get('resize-deferred'), false);
    assert.equal(readOutput(h.terminal).text, 'a!cdefghijklmnopqrstuvwxyz123456789');
    assert.equal(h.terminal.textarea.readOnly, true);
    assert.equal(h.terminal.textarea.attributes.get('inputmode'), 'none');
    for (const type of ['keydown', 'keyup']) {
      for (const shiftKey of [false, true]) assert.equal(h.keyHandler({ type, key: 'Tab', shiftKey }), false);
    }
    assert.equal(h.keyHandler({ type: 'keydown', key: 'Enter' }), true);
  });
});

test('shipping page retries deferred geometry after output without delaying or replaying bytes', { timeout: 2000 }, async () => {
  await withPage({ cols: 4, rows: 10 }, async h => {
    h.frame();
    const output = 'abcdefghijklmnopqrstuvwxyz123456789';
    await h.write(output + '\x1b[1;2H');
    h.resize(2, 10);
    h.frame();
    assert.equal(h.resizeOutput.pending, true);
    const cursorMove = Buffer.from('\x1b[9;4H');
    await h.receive(cursorMove, 8);
    assert.deepEqual([...h.writes.at(-1)], [...cursorMove]);
    assert.deepEqual(h.acknowledgments, [8]);
    assert.equal(h.terminal.cols, 4);
    assert.equal(h.frames.size, 1);
    h.frame();
    assert.equal(h.terminal.cols, 2);
    assert.equal(h.resizeOutput.pending, false);
    assert.equal(h.classes.get('resize-deferred'), false);
    assert.equal(readOutput(h.terminal).text, output);
    await h.receive([90], 9);
    assert.equal(h.frames.size, 0);
    assert.deepEqual(h.acknowledgments, [8, 9]);
    assert.equal(h.writes.length, 3);
    assert.equal(readOutput(h.terminal).text, output + 'Z');
  });
});

// The reader must omit xterm's artificial one-cell wide-wrap gap without
// discarding written spaces or intentional cursor padding before that gap.
for (const scenario of [
  { name: 'wide edge spacer', chunks: ['abcd界e'], expected: 'abcd界e' },
  { name: 'written space before a wide edge', chunks: ['abcd 界e'], expected: 'abcd 界e' },
  { name: 'interior cursor spacing before a wide edge', chunks: ['ab\x1b[5G界e'], expected: 'ab  界e' },
  { name: 'hard line break before a wide cell', chunks: ['abcd\r\n界e'], expected: 'abcd\n界e' },
  {
    name: 'UTF-8 and combining chunks at a wide edge',
    chunks: [
      Buffer.from('abcd界e\u0301').subarray(0, 6),
      Buffer.from('abcd界e\u0301').subarray(6, 9),
      Buffer.from('abcd界e\u0301').subarray(9),
    ],
    expected: 'abcd界e\u0301',
  },
]) {
  test(`shipping reader preserves logical text around ${scenario.name}`, { timeout: 2000 }, async () => {
    await withTerminal({ cols: 5, rows: 6 }, async (terminal, write) => {
      for (const chunk of scenario.chunks) await write(chunk);
      for (const cols of [5, 3, 5]) {
        terminal.resize(cols, 6);
        const snapshot = readOutput(terminal);
        assert.equal(snapshot.text, scenario.expected, `Read output at ${cols} columns`);
        assert.equal(snapshot.truncated, false);
      }
    });
  });
}
