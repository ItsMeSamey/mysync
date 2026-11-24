/*
 * Encode terminal Key actions without focusing xterm or synthesizing DOM events.
 * Read only terminal.modes (the public xterm API) at dispatch time.
 *
 * key is the native adapter's semantic key; keyCode is DOM-style legacy metadata,
 * never an Android KeyEvent code. Do not infer a key from that number: Dead,
 * Process and unknown keys must remain with their native owner.
 *
 * null means no remote bytes. The native owner handles Meta, clipboard shortcuts,
 * Shift+Page scrolling, composition and AltGr before dispatch. Repeat keydowns
 * each call this function once; repeat does not multiply the returned bytes.
 * Commit and Paste actions use xterm.input / xterm.paste outside this encoder.
 */
(function (root) {
  'use strict';

  const ESC = '\x1b';
  const CURSOR = Object.freeze({
    ArrowUp: 'A', ArrowDown: 'B', ArrowRight: 'C', ArrowLeft: 'D',
    Home: 'H', End: 'F',
  });
  const FUNCTIONS = Object.freeze({
    F1: 'P', F2: 'Q', F3: 'R', F4: 'S',
    F5: 15, F6: 17, F7: 18, F8: 19,
    F9: 20, F10: 21, F11: 23, F12: 24,
  });
  // Explicit physical keypad names only. The native adapter resolves NumLock-off
  // navigation before dispatch. ANSI keypad table:
  // https://www.invisible-island.net/xterm/ctlseqs/ctlseqs.html#h3-VT220-Style-Function-Keys
  const KEYPAD = Object.freeze({
    Numpad0: ['0', 'p'], Numpad1: ['1', 'q'], Numpad2: ['2', 'r'],
    Numpad3: ['3', 's'], Numpad4: ['4', 't'], Numpad5: ['5', 'u'],
    Numpad6: ['6', 'v'], Numpad7: ['7', 'w'], Numpad8: ['8', 'x'],
    Numpad9: ['9', 'y'], NumpadEnter: ['Enter', 'M'],
    NumpadMultiply: ['*', 'j'], NumpadAdd: ['+', 'k'],
    NumpadComma: [',', 'l'], NumpadSubtract: ['-', 'm'],
    NumpadDecimal: ['.', 'n'], NumpadDivide: ['/', 'o'], NumpadEqual: ['=', 'X'],
  });
  const CONTROLS = Object.freeze({
    ' ': '\x00', '@': '\x00',
    '[': '\x1b', '\\': '\x1c', ']': '\x1d',
    '^': '\x1e', '_': '\x1f', '?': '\x7f',
    '3': '\x1b', '4': '\x1c', '5': '\x1d',
    '6': '\x1e', '7': '\x1f', '8': '\x7f',
  });
  const own = (object, key) => Object.prototype.hasOwnProperty.call(object, key);

  function scalarPrintable(key) {
    const code = key.codePointAt(0);
    return key.length === (code > 0xffff ? 2 : 1) &&
      code >= 0x20 && !(code >= 0x7f && code <= 0x9f) &&
      !(code >= 0xd800 && code <= 0xdfff);
  }

  function centeralTerminalKey(action, modes) {
    if (!action || typeof action.key !== 'string' || action.meta === true) return null;
    const key = action.key;
    const shift = action.shift === true;
    const ctrl = action.ctrl === true;
    const alt = action.alt === true;
    const modifier = 1 + (shift ? 1 : 0) + (alt ? 2 : 0) + (ctrl ? 4 : 0);
    const prefix = alt ? ESC : '';

    if (own(KEYPAD, key)) {
      const value = KEYPAD[key];
      if (modes?.applicationKeypadMode === true) {
        // No public negotiated modifyKeypadKeys state is available. Do not
        // fabricate modified application-keypad sequences.
        return modifier === 1 ? ESC + 'O' + value[1] : null;
      }
      return centeralTerminalKey({ ...action, key: value[0] }, modes);
    }

    if (own(CURSOR, key)) {
      const final = CURSOR[key];
      if (modifier !== 1) return ESC + '[1;' + modifier + final;
      return ESC + (modes?.applicationCursorKeysMode === true ? 'O' : '[') + final;
    }

    if (own(FUNCTIONS, key)) {
      const value = FUNCTIONS[key];
      if (typeof value === 'string') {
        return modifier === 1 ? ESC + 'O' + value : ESC + '[1;' + modifier + value;
      }
      return ESC + '[' + value + (modifier === 1 ? '' : ';' + modifier) + '~';
    }

    switch (key) {
      case 'Enter':
        return prefix + '\r';
      case 'Backspace':
        return prefix + (ctrl ? '\x08' : '\x7f');
      case 'Tab':
        return shift ? ESC + '[Z' : '\t';
      case 'Escape':
        return prefix + ESC;
      case 'Insert':
        // Stock xterm leaves Shift/Ctrl+Insert to local clipboard handling.
        return shift || ctrl ? null : ESC + '[2~';
      case 'Delete':
        return ESC + '[3' + (modifier === 1 ? '' : ';' + modifier) + '~';
      case 'PageUp':
      case 'PageDown': {
        if (shift) return null;
        const number = key === 'PageUp' ? 5 : 6;
        // Stock xterm encodes Alt+Page as plain Page; Ctrl adds its modifier.
        return ESC + '[' + number + (ctrl ? ';' + modifier : '') + '~';
      }
    }

    if (!scalarPrintable(key)) return null;
    if (ctrl) {
      let control;
      if (/^[a-zA-Z]$/.test(key)) control = String.fromCharCode(key.toUpperCase().charCodeAt(0) - 64);
      else if (own(CONTROLS, key)) control = CONTROLS[key];
      else return null;
      return prefix + control;
    }
    // key already contains the keyboard layout's character and shift/caps case.
    return prefix + key;
  }

  if (typeof module === 'object' && module.exports) module.exports = centeralTerminalKey;
  else root.centeralTerminalKey = centeralTerminalKey;
})(typeof globalThis === 'object' ? globalThis : this);
