'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const encode = require('../../main/assets/xterm/terminal-key-encoder.js');

function key(value, modifiers = {}, modes = {}) {
  return encode({ key: value, keyCode: 0, shift: false, ctrl: false, alt: false,
    meta: false, repeat: false, ...modifiers }, modes);
}

test('cursor keys use the current public mode for every dispatch', () => {
  const modes = { applicationCursorKeysMode: false };
  const golden = [
    ['ArrowUp', '\x1b[A', '\x1bOA'], ['ArrowDown', '\x1b[B', '\x1bOB'],
    ['ArrowRight', '\x1b[C', '\x1bOC'], ['ArrowLeft', '\x1b[D', '\x1bOD'],
    ['Home', '\x1b[H', '\x1bOH'], ['End', '\x1b[F', '\x1bOF'],
  ];
  for (const [name, normal, application] of golden) {
    modes.applicationCursorKeysMode = false;
    assert.equal(key(name, {}, modes), normal, name);
    modes.applicationCursorKeysMode = true;
    assert.equal(key(name, {}, modes), application, name);
    modes.applicationCursorKeysMode = false;
    assert.equal(key(name, {}, modes), normal, name);
  }
});

test('modified cursor keys override application mode using xterm modifier values', () => {
  const golden = [
    [{ shift: true }, '\x1b[1;2A'],
    [{ alt: true }, '\x1b[1;3A'],
    [{ shift: true, alt: true }, '\x1b[1;4A'],
    [{ ctrl: true }, '\x1b[1;5A'],
    [{ shift: true, ctrl: true }, '\x1b[1;6A'],
    [{ ctrl: true, alt: true }, '\x1b[1;7A'],
    [{ shift: true, ctrl: true, alt: true }, '\x1b[1;8A'],
  ];
  for (const [modifiers, expected] of golden) {
    assert.equal(key('ArrowUp', modifiers), expected);
    assert.equal(key('ArrowUp', modifiers, { applicationCursorKeysMode: true }), expected);
  }
  assert.equal(key('Home', { alt: true }), '\x1b[1;3H');
  assert.equal(key('End', { ctrl: true, shift: true }), '\x1b[1;6F');
  assert.equal(key('ArrowLeft', { ctrl: true }), '\x1b[1;5D');
  assert.equal(key('ArrowRight', { ctrl: true }), '\x1b[1;5C');
  assert.equal(key('ArrowDown', { alt: true }), '\x1b[1;3B');
});

test('F1 through F12 emit the specified normal and modified sequences', () => {
  const golden = [
    ['F1', '\x1bOP', '\x1b[1;5P'], ['F2', '\x1bOQ', '\x1b[1;5Q'],
    ['F3', '\x1bOR', '\x1b[1;5R'], ['F4', '\x1bOS', '\x1b[1;5S'],
    ['F5', '\x1b[15~', '\x1b[15;5~'], ['F6', '\x1b[17~', '\x1b[17;5~'],
    ['F7', '\x1b[18~', '\x1b[18;5~'], ['F8', '\x1b[19~', '\x1b[19;5~'],
    ['F9', '\x1b[20~', '\x1b[20;5~'], ['F10', '\x1b[21~', '\x1b[21;5~'],
    ['F11', '\x1b[23~', '\x1b[23;5~'], ['F12', '\x1b[24~', '\x1b[24;5~'],
  ];
  for (const [name, plain, control] of golden) {
    assert.equal(key(name), plain, name);
    assert.equal(key(name, { ctrl: true }), control, name);
  }
  assert.equal(key('F1', { alt: true, shift: true }), '\x1b[1;4P');
  assert.equal(key('F12', { alt: true, shift: true, ctrl: true }), '\x1b[24;8~');
});

test('Enter, Backspace, Escape, Tab and Backtab preserve control bytes', () => {
  const golden = [
    ['Enter', {}, '\r'], ['Enter', { ctrl: true, shift: true }, '\r'],
    ['Enter', { alt: true }, '\x1b\r'],
    ['Backspace', {}, '\x7f'], ['Backspace', { shift: true }, '\x7f'],
    ['Backspace', { ctrl: true }, '\x08'],
    ['Backspace', { alt: true }, '\x1b\x7f'],
    ['Backspace', { ctrl: true, alt: true }, '\x1b\x08'],
    ['Escape', {}, '\x1b'], ['Escape', { alt: true }, '\x1b\x1b'],
    ['Tab', {}, '\t'], ['Tab', { ctrl: true, alt: true }, '\t'],
    ['Tab', { shift: true }, '\x1b[Z'],
    ['Tab', { ctrl: true, shift: true, alt: true }, '\x1b[Z'],
  ];
  for (const [name, modifiers, expected] of golden) assert.equal(key(name, modifiers), expected);
});

test('Insert, Delete and Page keys retain the bundled terminal shortcut policy', () => {
  const golden = [
    ['Insert', {}, '\x1b[2~'], ['Insert', { alt: true }, '\x1b[2~'],
    ['Delete', {}, '\x1b[3~'], ['Delete', { shift: true }, '\x1b[3;2~'],
    ['Delete', { alt: true }, '\x1b[3;3~'],
    ['Delete', { ctrl: true, alt: true, shift: true }, '\x1b[3;8~'],
    ['PageUp', {}, '\x1b[5~'], ['PageDown', {}, '\x1b[6~'],
    ['PageUp', { alt: true }, '\x1b[5~'], ['PageDown', { alt: true }, '\x1b[6~'],
    ['PageUp', { ctrl: true }, '\x1b[5;5~'],
    ['PageDown', { ctrl: true, alt: true }, '\x1b[6;7~'],
  ];
  for (const [name, modifiers, expected] of golden) assert.equal(key(name, modifiers), expected);
  for (const modifiers of [{ shift: true }, { ctrl: true }, { shift: true, ctrl: true, alt: true }]) {
    assert.equal(key('Insert', modifiers), null, 'native clipboard owns modified Insert');
  }
  for (const name of ['PageUp', 'PageDown']) {
    assert.equal(key(name, { shift: true }), null, 'native scroll owns Shift+Page');
    assert.equal(key(name, { shift: true, ctrl: true, alt: true }), null);
  }
});

test('Ctrl letters are ASCII controls regardless of caps or shift state', () => {
  for (let index = 0; index < 26; index++) {
    const lower = String.fromCharCode(97 + index);
    const upper = lower.toUpperCase();
    const expected = String.fromCharCode(1 + index);
    assert.equal(key(lower, { ctrl: true }), expected, lower);
    assert.equal(key(upper, { ctrl: true, shift: true }), expected, upper);
    assert.equal(key(lower, { ctrl: true, alt: true }), '\x1b' + expected, lower);
  }
});

test('Ctrl punctuation uses semantic symbols, not physical key-code guesses', () => {
  const golden = [
    [' ', '\x00'], ['@', '\x00'], ['[', '\x1b'], ['\\', '\x1c'], [']', '\x1d'],
    ['^', '\x1e'], ['_', '\x1f'], ['?', '\x7f'],
    ['3', '\x1b'], ['4', '\x1c'], ['5', '\x1d'],
    ['6', '\x1e'], ['7', '\x1f'], ['8', '\x7f'],
  ];
  for (const [name, expected] of golden) {
    assert.equal(key(name, { ctrl: true, keyCode: 0 }), expected, name);
    assert.equal(key(name, { ctrl: true, alt: true, keyCode: 0 }), '\x1b' + expected, name);
  }
  assert.equal(key('@', { ctrl: true, shift: true, keyCode: 50 }), '\x00');
  assert.equal(key('_', { ctrl: true, keyCode: 189 }), '\x1f');
  assert.equal(key('?', { ctrl: true, shift: true, keyCode: 191 }), '\x7f');
  for (const name of ['0', '1', '2', '9', '-', '/', '=', '\u00e9']) {
    assert.equal(key(name, { ctrl: true }), null, 'unsupported Ctrl+' + name);
  }
});

test('printable layout text and Alt prefixes retain exact case and Unicode scalars', () => {
  for (const name of ['a', 'A', '!', '?', ' ', '\u00e9', '\u754c', '\ud83d\ude00']) {
    assert.equal(key(name), name);
    assert.equal(key(name, { alt: true }), '\x1b' + name);
  }
  assert.equal(key('a', { shift: true }), 'a', 'do not guess keyboard layout/caps case');
  assert.equal(key('A', { alt: true, shift: true, keyCode: 65 }), '\x1bA');
  assert.equal(key('!', { alt: true, shift: true, keyCode: 49 }), '\x1b!');
  assert.equal(key('?', { alt: true, shift: true, keyCode: 191 }), '\x1b?');
});

test('explicit keypad keys use numeric or ANSI application-keypad mode', () => {
  const golden = [
    ['Numpad0', '0', '\x1bOp'], ['Numpad1', '1', '\x1bOq'],
    ['Numpad2', '2', '\x1bOr'], ['Numpad3', '3', '\x1bOs'],
    ['Numpad4', '4', '\x1bOt'], ['Numpad5', '5', '\x1bOu'],
    ['Numpad6', '6', '\x1bOv'], ['Numpad7', '7', '\x1bOw'],
    ['Numpad8', '8', '\x1bOx'], ['Numpad9', '9', '\x1bOy'],
    ['NumpadMultiply', '*', '\x1bOj'], ['NumpadAdd', '+', '\x1bOk'],
    ['NumpadComma', ',', '\x1bOl'], ['NumpadSubtract', '-', '\x1bOm'],
    ['NumpadDecimal', '.', '\x1bOn'], ['NumpadDivide', '/', '\x1bOo'],
    ['NumpadEqual', '=', '\x1bOX'], ['NumpadEnter', '\r', '\x1bOM'],
  ];
  for (const [name, numeric, application] of golden) {
    assert.equal(key(name), numeric, name);
    assert.equal(key(name, {}, { applicationKeypadMode: true }), application, name);
    assert.equal(key(name, {}, { applicationKeypadMode: false }), numeric, name);
  }
  assert.equal(key('Enter', {}, { applicationKeypadMode: true }), '\r', 'main Enter stays CR');
  assert.equal(key('1', {}, { applicationKeypadMode: true }), '1', 'top row stays printable');
  assert.equal(key('ArrowLeft', {}, { applicationKeypadMode: true }), '\x1b[D');
});

test('keypad modifiers use numeric semantics but never invent negotiated keypad sequences', () => {
  assert.equal(key('NumpadEnter', { alt: true }), '\x1b\r');
  assert.equal(key('Numpad3', { ctrl: true }), '\x1b');
  assert.equal(key('NumpadAdd', { alt: true }), '\x1b+');
  for (const name of ['NumpadEnter', 'Numpad1', 'NumpadAdd']) {
    for (const modifiers of [{ shift: true }, { ctrl: true }, { alt: true }]) {
      assert.equal(key(name, modifiers, { applicationKeypadMode: true }), null);
    }
  }
});

test('Meta belongs to the system even for otherwise recognized terminal keys', () => {
  for (const name of ['a', 'ArrowUp', 'Enter', 'Tab', 'F1', 'Delete', 'NumpadEnter']) {
    assert.equal(key(name, { meta: true }), null);
    assert.equal(key(name, { meta: true, ctrl: true, alt: true, shift: true }), null);
  }
});

test('dead, IME, malformed and unsupported keys cannot fabricate remote bytes', () => {
  for (const name of ['', 'Dead', 'Process', 'Unidentified', 'AltGraph', 'Shift',
    'Control', 'Alt', 'Meta', 'Back', 'F0', 'F13', 'NumpadClear', 'MediaPlayPause',
    'constructor', '__proto__', 'toString', 'ab', 'e\u0301',
    '\ud800', '\udfff', '\x00', '\n', '\r', '\x7f', '\x85']) {
    assert.equal(key(name, { keyCode: 65 }), null, JSON.stringify(name));
    assert.equal(key(name, { keyCode: 65, ctrl: true, alt: true }), null, JSON.stringify(name));
  }
  for (const invalid of [null, undefined, {}, { key: 65 }, { keyCode: 38 }]) {
    assert.equal(encode(invalid, {}), null);
  }
});

test('repeat does not duplicate bytes and inputs remain unchanged', () => {
  const action = Object.freeze({ key: 'ArrowUp', ctrl: true, alt: true, shift: false,
    meta: false, keyCode: 38, repeat: true });
  const modes = Object.freeze({ applicationCursorKeysMode: true });
  assert.equal(encode(action, modes), '\x1b[1;7A');
  assert.equal(encode(action, modes), '\x1b[1;7A');
  assert.equal(encode({ ...action, repeat: false }, modes), '\x1b[1;7A');
});

test('browser export works without DOM, focus hooks, or private terminal internals', () => {
  const source = fs.readFileSync(require.resolve('../../main/assets/xterm/terminal-key-encoder.js'), 'utf8');
  const context = vm.createContext({});
  vm.runInContext(source, context, { timeout: 1000 });
  assert.equal(typeof context.centeralTerminalKey, 'function');
  assert.equal(context.centeralTerminalKey({ key: 'ArrowUp' }, { applicationCursorKeysMode: true }), '\x1bOA');
  assert.equal(context.centeralTerminalKey({ key: 'c', ctrl: true }, {}), '\x03');
});
