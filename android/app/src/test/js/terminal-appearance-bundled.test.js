"use strict";

const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { dirname, resolve } = require('node:path');
const { createHash } = require('node:crypto');
const { runInNewContext } = require('node:vm');

// The private proposal can use the unchanged shipping bundle without copying it.
// Applied source resolves the sibling assets. The page always comes from the
// candidate source, so these cases exercise its actual appearance setter.
const bundlePath = process.env.CENTERAL_XTERM_BUNDLE
  ? resolve(process.env.CENTERAL_XTERM_BUNDLE)
  : require.resolve('../../main/assets/xterm/xterm.js');
assert.equal(createHash('sha256').update(readFileSync(bundlePath)).digest('hex'),
  'fa7dceda41a9b53fe8ac1c306e554dd093bbeb49087ca12cd64549a2dd3dccba');
global.self = globalThis;
const { Terminal } = require(bundlePath);
const readOutput = require(resolve(dirname(bundlePath), 'output-reader.js'));
const centeralPreserveOutputOnResize = require(resolve(dirname(bundlePath), 'resize-output.js'));
const page = readFileSync(require.resolve('../../main/assets/xterm/index.html'), 'utf8');
const constructorStart = page.indexOf('const terminal = new Terminal(');
const openStart = page.indexOf('terminal.open(', constructorStart);
const appearanceStart = page.indexOf('window.centeralSetAppearance =');
const appearanceEnd = page.indexOf('window.centeralReceive =', appearanceStart);
assert.ok(constructorStart >= 0 && openStart > constructorStart);
assert.ok(appearanceStart > openStart && appearanceEnd > appearanceStart);
const initialization = page.slice(constructorStart, openStart);
const appearanceSetter = page.slice(appearanceStart, appearanceEnd);

const ansiKeys = [
  'black', 'red', 'green', 'yellow', 'blue', 'magenta', 'cyan', 'white',
  'brightBlack', 'brightRed', 'brightGreen', 'brightYellow',
  'brightBlue', 'brightMagenta', 'brightCyan', 'brightWhite',
];
const light = Object.freeze({
  background: '#faf8ff', foreground: '#201a29', accent: '#6842a4',
  selection: '#e7ddf6', dark: false, fontSize: 14, lineHeight: 1.4, fontWeight: 400,
});
const dark = Object.freeze({
  background: '#18121e', foreground: '#eaddf0', accent: '#d4b8ff',
  selection: '#4c435b', dark: true, fontSize: 14, lineHeight: 1.4, fontWeight: 400,
});
const plain = value => JSON.parse(JSON.stringify(value));

function bufferSnapshot(buffer) {
  return {
    type: buffer.type, cursorX: buffer.cursorX, cursorY: buffer.cursorY,
    baseY: buffer.baseY, viewportY: buffer.viewportY,
    lines: Array.from({ length: buffer.length }, (_, row) => {
      const line = buffer.getLine(row);
      return {
        isWrapped: line.isWrapped,
        cells: Array.from({ length: line.length }, (_, column) => {
          const cell = line.getCell(column);
          return {
            text: cell.getChars(), width: cell.getWidth(),
            fgMode: cell.getFgColorMode(), fg: cell.getFgColor(),
            bgMode: cell.getBgColorMode(), bg: cell.getBgColor(),
            bold: cell.isBold(), italic: cell.isItalic(), underline: cell.isUnderline(),
          };
        }),
      };
    }),
  };
}

function retainedState(terminal) {
  return {
    normal: bufferSnapshot(terminal.buffer.normal),
    alternate: bufferSnapshot(terminal.buffer.alternate),
    active: terminal.buffer.active.type,
    output: plain(readOutput(terminal)),
    cols: terminal.cols, rows: terminal.rows,
    disableStdin: terminal.options.disableStdin,
    cursorBlink: terminal.options.cursorBlink,
    cursorStyle: terminal.options.cursorStyle,
    fontFamily: terminal.options.fontFamily,
    scrollback: terminal.options.scrollback,
  };
}

async function withTerminal(check) {
  const css = new Map();
  const rootStyle = { setProperty(name, value) { css.set(name, value); } };
  const terminalStyle = { visibility: 'hidden' };
  let fitRequests = 0;
  const window = {};
  const document = {
    documentElement: { style: rootStyle },
    getElementById(id) {
      assert.equal(id, 'terminal');
      return { style: terminalStyle };
    },
  };
  // This deliberately omits terminal.open and browser rendering. It uses the
  // bundled parser, cell model and options implementation with only the DOM
  // properties touched by the actual appearance setter supplied here.
  const { terminal } = runInNewContext(
    initialization + '\n' + appearanceSetter + '\n({ terminal })',
    {
      Terminal: class {
        constructor(shippingOptions) {
          return new Terminal({ ...shippingOptions, cols: 40, rows: 8, scrollback: 100 });
        }
      },
      centeralPreserveOutputOnResize,
      document,
      window,
      scheduleFit() { fitRequests += 1; },
    },
  );
  const write = text => new Promise(resolveWrite => terminal.write(text, resolveWrite));
  const appearanceState = () => ({
    theme: plain(terminal.options.theme),
    fontSize: terminal.options.fontSize,
    lineHeight: terminal.options.lineHeight,
    fontWeight: terminal.options.fontWeight,
    fontWeightBold: terminal.options.fontWeightBold,
    css: Object.fromEntries(css),
    colorScheme: rootStyle.colorScheme,
    visibility: terminalStyle.visibility,
    fitRequests,
  });
  try {
    await check({
      terminal, write, setAppearance: window.centeralSetAppearance,
      appearanceState, fitRequests: () => fitRequests,
    });
  } finally {
    terminal.dispose();
  }
}

// These are model/option regressions. Native WebView paint, layout after the
// scheduled fit, keyboard, IME and accessibility still require device checks.
test('effective light/dark colors and typography preserve ANSI/Unicode transcript and cursor',
  { timeout: 2000 }, async () => {
    await withTerminal(async ({ terminal, write, setAppearance, appearanceState, fitRequests }) => {
      await write('start\r\n\x1b[31;1mred\x1b[0m 界😀e\u0301\r\nretained tail\x1b[2;3H');
      const before = retainedState(terminal);
      const originalFamily = terminal.options.fontFamily;
      for (const appearance of [
        light,
        dark,
        { ...light, fontSize: 22.5, lineHeight: 1.65, fontWeight: 600 },
      ]) {
        const previousFits = fitRequests();
        assert.equal(setAppearance(appearance), true);
        assert.deepEqual(retainedState(terminal), before);
        const applied = appearanceState();
        assert.equal(applied.theme.background, appearance.background);
        assert.equal(applied.theme.foreground, appearance.foreground);
        assert.equal(applied.theme.cursor, appearance.accent);
        assert.equal(applied.theme.cursorAccent, appearance.background);
        assert.equal(applied.theme.selectionBackground, appearance.selection);
        assert.equal(applied.theme.selectionForeground, appearance.foreground);
        assert.equal(applied.fontSize, appearance.fontSize);
        assert.equal(applied.lineHeight, appearance.lineHeight);
        assert.equal(applied.fontWeight, appearance.fontWeight);
        assert.equal(applied.fontWeightBold, Math.min(900, appearance.fontWeight + 300));
        assert.equal(terminal.options.fontFamily, originalFamily);
        assert.deepEqual(applied.css, {
          '--canvas': appearance.background, '--text': appearance.foreground,
          '--accent': appearance.accent, '--scrollbar': appearance.accent,
        });
        assert.equal(applied.colorScheme, appearance.dark ? 'dark' : 'light');
        assert.equal(applied.visibility, 'visible');
        assert.equal(fitRequests(), previousFits + 1);
      }
    });
  });

test('light and dark replace every ANSI palette entry and discard stale theme entries',
  { timeout: 2000 }, async () => {
    await withTerminal(async ({ terminal, setAppearance, appearanceState }) => {
      const originalDark = plain(terminal.options.theme);
      terminal.options.theme = {
        ...terminal.options.theme, selectionInactiveBackground: '#010203',
      };
      assert.equal(setAppearance(light), true);
      const appliedLight = appearanceState().theme;
      assert.equal('selectionInactiveBackground' in appliedLight, false);
      assert.deepEqual(Object.keys(appliedLight).sort(), [
        ...ansiKeys, 'background', 'foreground', 'cursor', 'cursorAccent',
        'selectionBackground', 'selectionForeground',
      ].sort());
      for (const key of ansiKeys) {
        assert.match(appliedLight[key], /^#[0-9a-f]{6}$/i, key);
        assert.notEqual(appliedLight[key], originalDark[key], key + ' retained its dark palette');
      }

      assert.equal(setAppearance(dark), true);
      const appliedDark = appearanceState().theme;
      for (const key of ansiKeys) {
        assert.equal(appliedDark[key], originalDark[key], key + ' failed to restore its dark palette');
        assert.notEqual(appliedDark[key], appliedLight[key], key + ' retained its light palette');
      }
      assert.deepEqual(Object.keys(appliedDark).sort(), Object.keys(appliedLight).sort());
    });
  });

test('theme/font changes keep both alternate and normal buffers and never reopen ended input',
  { timeout: 2000 }, async () => {
    await withTerminal(async ({ terminal, write, setAppearance }) => {
      await write('normal 界\x1b[?1049h\x1b[H\x1b[32malt 😀\x1b[0m\r\nsecond\x1b[1;2H');
      assert.equal(terminal.buffer.active.type, 'alternate');
      const before = retainedState(terminal);
      assert.equal(setAppearance(light), true);
      assert.deepEqual(retainedState(terminal), before);
      assert.equal(setAppearance({ ...dark, fontSize: 28, lineHeight: 1.8, fontWeight: 500 }), true);
      assert.deepEqual(retainedState(terminal), before);
      assert.equal(terminal.options.disableStdin, true);
      await write('\x1b[?1049l');
      assert.equal(readOutput(terminal).text, 'normal 界');
    });
  });

test('appearance leaves the existing input-enabled state unchanged as well',
  { timeout: 2000 }, async () => {
    await withTerminal(async ({ terminal, write, setAppearance }) => {
      terminal.options.disableStdin = false;
      terminal.options.cursorBlink = true;
      await write('still connected');
      const before = retainedState(terminal);
      assert.equal(setAppearance(light), true);
      assert.deepEqual(retainedState(terminal), before);
      terminal.options.disableStdin = true;
      terminal.options.cursorBlink = false;
      const ended = retainedState(terminal);
      assert.equal(setAppearance(dark), true);
      assert.deepEqual(retainedState(terminal), ended);
    });
  });

test('invalid appearance is rejected before any option, CSS, transcript or fit mutation',
  { timeout: 2000 }, async () => {
    await withTerminal(async ({ terminal, write, setAppearance, appearanceState }) => {
      await write('retained \x1b[34mblue\x1b[0m 界');
      const initialOptions = appearanceState();
      const initialTranscript = retainedState(terminal);
      assert.equal(setAppearance(null), false);
      assert.deepEqual(appearanceState(), initialOptions);
      assert.deepEqual(retainedState(terminal), initialTranscript);
      assert.equal(appearanceState().visibility, 'hidden');

      assert.equal(setAppearance(light), true);
      const options = appearanceState();
      const transcript = retainedState(terminal);
      const invalid = [
        undefined, null, false, {}, [],
        { ...light, background: '#fff' },
        { ...light, foreground: 'white' },
        { ...light, accent: '#12345g' },
        { ...light, selection: '#12345678' },
        { ...light, dark: 'false' },
        { ...light, fontSize: 0 },
        { ...light, fontSize: -1 },
        { ...light, fontSize: NaN },
        { ...light, fontSize: Infinity },
        { ...light, lineHeight: 0.9 },
        { ...light, lineHeight: NaN },
        { ...light, lineHeight: Infinity },
        { ...light, fontWeight: 99 },
        { ...light, fontWeight: 901 },
        { ...light, fontWeight: 400.5 },
        { ...light, fontWeight: '400' },
      ];
      for (const value of invalid) {
        assert.equal(setAppearance(value), false);
        assert.deepEqual(appearanceState(), options);
        assert.deepEqual(retainedState(terminal), transcript);
      }
    });
  });
