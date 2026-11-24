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
const readOutput = require(resolve(dirname(bundlePath), 'output-reader.js'));
const preserveOutput = require(resolve(dirname(bundlePath), 'resize-output.js'));
const page = readFileSync(require.resolve('../../main/assets/xterm/index.html'), 'utf8');
const constructorStart = page.indexOf('const terminal = new Terminal(');
const openStart = page.indexOf('terminal.open(', constructorStart);
const geometryStart = page.indexOf('let nativeReady = false;', openStart);
const scriptEnd = page.indexOf('</script>', geometryStart);
assert.ok(constructorStart >= 0 && openStart > constructorStart);
assert.ok(geometryStart > openStart && scriptEnd > geometryStart);
const initialization = page.slice(constructorStart, openStart);
const geometryAndBootstrap = page.slice(geometryStart, scriptEnd);

// Execute the candidate constructor, fit function, scheduling/appearance code,
// and legacy bootstrap. Only terminal.open/input wiring are omitted. Geometry
// comes from a controlled minimal DOM; the parser, resize and legacy adapter
// are the actual shipped implementations. This is not WebView/compositor proof.
async function withTerminal(protocol, check) {
  let terminal;
  let nativeResize;
  let protocolReads = 0;
  let legacyAdapterInstalls = 0;
  let readyHook = () => {};
  let observer;
  let fontsReady;
  let nextFrame = 1;
  const frames = new Map();
  const calls = [];
  const measurements = {
    screen: true, width: 820, height: 504, cellWidth: 10, cellHeight: 20,
  };
  const css = new Map();
  const classes = new Map();
  const rootStyle = { setProperty(name, value) { css.set(name, value); } };
  const container = {
    get clientWidth() { return measurements.width; },
    get clientHeight() { return measurements.height; },
    style: {
      visibility: 'hidden',
      setProperty(name, value) { css.set(name, value); },
    },
    classList: { toggle(name, enabled) { classes.set(name, enabled); } },
    querySelector(selector) {
      assert.equal(selector, '.xterm-screen');
      return measurements.screen ? {
        getBoundingClientRect() {
          return {
            width: terminal.cols * measurements.cellWidth,
            height: terminal.rows * measurements.cellHeight,
          };
        },
      } : null;
    },
  };
  const windowEvents = new Map();
  const viewportEvents = new Map();
  const window = {
    innerHeight: 700,
    visualViewport: {
      height: 600,
      addEventListener(name, callback) { viewportEvents.set(name, callback); },
    },
    addEventListener(name, callback) { windowEvents.set(name, callback); },
  };
  const document = {
    documentElement: { style: rootStyle },
    getElementById(id) { assert.equal(id, 'terminal'); return container; },
    fonts: { ready: { then(callback) { fontsReady = callback; } } },
  };
  const native = {
    protocol() { protocolReads += 1; return protocol; },
    ready(columns, rows) {
      assert.equal(columns, terminal.cols, 'Ready must report the actual xterm grid');
      assert.equal(rows, terminal.rows);
      calls.push(['ready', columns, rows]);
      readyHook();
    },
    resize(columns, rows) {
      assert.equal(columns, terminal.cols, 'Resize must report the actual xterm grid');
      assert.equal(rows, terminal.rows);
      calls.push(['resize', columns, rows]);
    },
    consumed() {},
  };
  try {
    const api = runInNewContext(
      initialization + '\n' + geometryAndBootstrap +
        '\n({ terminal, ptyMode, resizeOutput, fitTerminal, scheduleFit })',
      {
        Terminal: class {
          constructor(options) {
            terminal = new Terminal({ ...options, cols: 40, rows: 8, scrollback: 100 });
            nativeResize = terminal.resize;
            return terminal;
          }
        },
        centeralPreserveOutputOnResize(value) {
          legacyAdapterInstalls += 1;
          return preserveOutput(value);
        },
        CenteralTerminal: native,
        document,
        window,
        ResizeObserver: class {
          constructor(callback) { observer = callback; }
          observe(target) { assert.equal(target, container); }
        },
        requestAnimationFrame(callback) {
          const id = nextFrame++;
          frames.set(id, callback);
          return id;
        },
        atob: value => Buffer.from(value, 'base64').toString('binary'),
      },
    );
    const flushFrame = () => {
      assert.equal(frames.size, 1, 'one coalesced fit frame must be queued');
      const [id, callback] = frames.entries().next().value;
      frames.delete(id);
      callback();
    };
    await check({
      ...api, calls, measurements, css, classes, rootStyle, container, window,
      write: text => new Promise(done => terminal.write(text, done)),
      observeResize: () => observer(),
      fontReady: () => fontsReady(),
      windowResize: () => windowEvents.get('resize')(),
      viewportResize: () => viewportEvents.get('resize')(),
      flushFrame,
      pendingFrames: () => frames.size,
      onReady: callback => { readyHook = callback; },
      protocolReads: () => protocolReads,
      legacyAdapterInstalls: () => legacyAdapterInstalls,
      nativeResize: () => nativeResize,
    });
  } finally {
    terminal?.dispose();
  }
}

test('explicit protocols select their parser behavior and unknown protocols are rejected',
  { timeout: 2000 }, async () => {
    for (const [protocol, pty] of [
      ['centeral.pty.v1', true], ['legacy', false],
    ]) {
      await withTerminal(protocol, async state => {
        assert.equal(state.protocolReads(), 1);
        assert.equal(state.ptyMode, pty);
        assert.equal(state.terminal.options.reflowCursorLine, !pty);
        assert.equal(state.terminal.options.convertEol, !pty);
        assert.equal(state.legacyAdapterInstalls(), pty ? 0 : 1);
        assert.equal(state.terminal.resize === state.nativeResize(), pty);
        assert.deepEqual(state.calls, pty ? [] : [['ready', 40, 8]]);
        await state.write('abc\nX');
        assert.equal(state.terminal.buffer.active.cursorY, 1);
        assert.equal(state.terminal.buffer.active.cursorX, pty ? 4 : 1);
        assert.equal(state.terminal.buffer.active.getLine(1).translateToString(true),
          pty ? '   X' : 'X');
      });
    }
    await assert.rejects(
      withTerminal('centeral.pty.v2', async () => {
        assert.fail('An unknown protocol must not reach terminal startup');
      }),
      /Unsupported terminal protocol/,
    );
  });

test('the existing constructor-only test seam remains usable without an Android bridge',
  { timeout: 2000 }, () => {
    let terminal;
    try {
      const actual = runInNewContext(initialization + '\n({ terminal, ptyMode, resizeOutput })', {
        Terminal: class {
          constructor(options) {
            terminal = new Terminal({ ...options, cols: 40, rows: 8, scrollback: 100 });
            return terminal;
          }
        },
        centeralPreserveOutputOnResize: preserveOutput,
      });
      assert.equal(actual.ptyMode, false);
      assert.equal(actual.resizeOutput.pending, false);
      assert.equal(terminal.options.convertEol, true);
      assert.equal(terminal.options.reflowCursorLine, true);
    } finally {
      terminal?.dispose();
    }
  });

test('PTY startup waits for actual measurements but a tiny positive viewport produces a bounded grid',
  { timeout: 2000 }, async () => {
    await withTerminal('centeral.pty.v1', async state => {
      const { measurements, calls } = state;
      measurements.screen = false;
      state.flushFrame();
      assert.deepEqual(calls, []);
      measurements.screen = true;
      for (const [width, height, cellWidth, cellHeight] of [
        [0, 100, 10, 20], [100, 0, 10, 20],
        [100, 100, 0, 20], [100, 100, 10, 0],
      ]) {
        Object.assign(measurements, { width, height, cellWidth, cellHeight });
        state.observeResize();
        state.flushFrame();
        assert.deepEqual(calls, []);
      }
      Object.assign(measurements, { width: 1, height: 1, cellWidth: 10, cellHeight: 20 });
      state.observeResize();
      state.flushFrame();
      assert.deepEqual(calls, [['ready', 2, 1]]);
      assert.equal(state.terminal.cols, 2);
      assert.equal(state.terminal.rows, 1);
      assert.equal(state.classes.get('resize-deferred'), false);
    });
  });

test('measured Ready occurs once and PTY Resize is emitted once per changed actual grid',
  { timeout: 2000 }, async () => {
    await withTerminal('centeral.pty.v1', async state => {
      state.flushFrame();
      assert.deepEqual(state.calls, [['ready', 80, 24]]);
      assert.equal(state.rootStyle.height, '600px');
      state.windowResize();
      state.viewportResize();
      state.fontReady();
      assert.equal(state.pendingFrames(), 1);
      state.flushFrame();
      assert.deepEqual(state.calls, [['ready', 80, 24]]);
      Object.assign(state.measurements, { width: 1020, height: 424 });
      state.observeResize();
      state.flushFrame();
      assert.deepEqual(state.calls, [['ready', 80, 24], ['resize', 100, 20]]);
      assert.equal(state.css.get('--retained-width'), '1000px');
      assert.equal(state.css.get('--retained-height'), '400px');
      state.window.visualViewport = undefined;
      state.windowResize();
      state.flushFrame();
      assert.equal(state.rootStyle.height, '700px');
      assert.equal(state.calls.length, 2);
    });
  });

test('each geometry axis respects the protocol bound without allocating a 4096-square grid',
  { timeout: 2000 }, async () => {
    for (const [width, height, columns, rows] of [
      [100000, 44, 4096, 1],
      [40, 100000, 2, 4096],
    ]) {
      await withTerminal('centeral.pty.v1', async state => {
        Object.assign(state.measurements, { width, height });
        state.flushFrame();
        assert.deepEqual(state.calls, [['ready', columns, rows]]);
        assert.equal(state.terminal.cols, columns);
        assert.equal(state.terminal.rows, rows);
      });
    }
  });

test('legacy startup and deferred transcript-preserving resize remain independent of PTY reporting',
  { timeout: 2000 }, async () => {
    await withTerminal('legacy', async state => {
      assert.deepEqual(state.calls, [['ready', 40, 8]]);
      state.measurements.width = 0;
      state.measurements.height = 0;
      state.flushFrame();
      assert.deepEqual(state.calls, [['ready', 40, 8]]);
      await state.write('first\r\nsecond\r\ntail\x1b[1;1H');
      const transcript = readOutput(state.terminal).text;
      Object.assign(state.measurements, { width: 420, height: 44 });
      state.observeResize();
      state.flushFrame();
      assert.equal(state.resizeOutput.pending, true);
      assert.equal(state.terminal.cols, 40);
      assert.equal(state.terminal.rows, 8);
      assert.equal(state.classes.get('resize-deferred'), true);
      assert.equal(state.css.get('--retained-height'), '160px');
      assert.equal(readOutput(state.terminal).text, transcript);
      assert.deepEqual(state.calls, [['ready', 40, 8]]);
      state.measurements.height = 184;
      state.observeResize();
      state.flushFrame();
      assert.equal(state.resizeOutput.pending, false);
      assert.equal(state.classes.get('resize-deferred'), false);
      assert.equal(readOutput(state.terminal).text, transcript);
      assert.deepEqual(state.calls, [['ready', 40, 8]]);
    });
  });

test('PTY resize uses the native grid even when the legacy cursor-preserving helper would defer',
  { timeout: 2000 }, async () => {
    await withTerminal('centeral.pty.v1', async state => {
      await state.write('first\r\nsecond\r\ntail\x1b[1;1H');
      Object.assign(state.measurements, { width: 420, height: 44 });
      state.flushFrame();
      assert.equal(state.legacyAdapterInstalls(), 0);
      assert.equal(state.resizeOutput.pending, false);
      assert.equal(state.terminal.cols, 40);
      assert.equal(state.terminal.rows, 1);
      assert.deepEqual(state.calls, [['ready', 40, 1]]);
      Object.assign(state.measurements, { width: 620, height: 64 });
      state.observeResize();
      state.flushFrame();
      assert.deepEqual(state.calls, [['ready', 40, 1], ['resize', 60, 2]]);
    });
  });

test('appearance delivery after measured Ready schedules a new measured Resize without startup deadlock',
  { timeout: 2000 }, async () => {
    await withTerminal('centeral.pty.v1', async state => {
      assert.equal(state.container.style.visibility, 'hidden');
      state.onReady(() => {
        assert.equal(state.window.centeralSetAppearance({
          background: '#faf8ff', foreground: '#201a29', accent: '#6842a4',
          selection: '#e7ddf6', dark: false, fontSize: 18, lineHeight: 1.4, fontWeight: 400,
        }), true);
        // The minimal DOM now exposes the new font's measured cell dimensions.
        // This does not claim browser text measurement or native paint coverage.
        state.measurements.cellWidth = 12;
        state.measurements.cellHeight = 24;
      });
      state.flushFrame();
      assert.deepEqual(state.calls, [['ready', 80, 24]]);
      assert.equal(state.container.style.visibility, 'visible');
      assert.equal(state.pendingFrames(), 1);
      state.flushFrame();
      assert.deepEqual(state.calls, [['ready', 80, 24], ['resize', 66, 20]]);
      assert.equal(state.pendingFrames(), 0);
    });
  });
