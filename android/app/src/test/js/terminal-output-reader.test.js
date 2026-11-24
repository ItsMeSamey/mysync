'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const readOutput = require('../../main/assets/xterm/output-reader.js');

function line(cells, isWrapped = false) {
  return { cells, isWrapped, length: cells.length };
}

function fixture(lines, type = 'normal') {
  const stats = { cellVisits: 0, reusableCells: 0 };
  let cachedCell;
  const active = {
    type,
    length: lines.length,
    getNullCell() {
      stats.reusableCells++;
      cachedCell = {
        getWidth() { return this.width; },
        getChars() { return this.chars; },
      };
      return cachedCell;
    },
    getLine(index) {
      const value = lines[index];
      if (!value) return undefined;
      return {
        length: value.length,
        isWrapped: value.isWrapped,
        translateToString() { assert.fail('Whole-row allocation is forbidden'); },
        getCell(column, reusable) {
          assert.equal(reusable, cachedCell);
          stats.cellVisits++;
          const entry = value.cells[column];
          if (entry === undefined) return undefined;
          reusable.width = typeof entry === 'string' ? 1 : entry.width;
          reusable.chars = typeof entry === 'string' ? entry : entry.chars;
          return reusable;
        },
      };
    },
  };
  return { terminal: { buffer: { active } }, stats };
}

function snapshot(lines, type) {
  const f = fixture(lines, type);
  return { result: readOutput(f.terminal), stats: f.stats };
}

test('an empty buffer returns an empty snapshot without allocating a cell', () => {
  const { result, stats } = snapshot([]);
  assert.deepEqual(result, {
    text: '', bufferType: 'normal', rowsRead: 0, rowsAvailable: 0,
    truncated: false, startsWrapped: false, columnsTruncated: false,
  });
  assert.equal(stats.reusableCells, 0);
});

test('hard lines, blank cells, leading spaces and soft-wrap spaces are preserved', () => {
  const { result, stats } = snapshot([
    line([' ', 'a', ' ', ' ']),
    line(['b'], true),
    line(['', '']),
    line(['c']),
  ]);
  assert.equal(result.text, ' a  b\n\nc');
  assert.equal(result.rowsRead, 4);
  assert.equal(result.truncated, false);
  assert.equal(result.startsWrapped, false);
  assert.equal(stats.reusableCells, 1);
});

test('wide continuations are skipped while Unicode and combining text survive', () => {
  const { result } = snapshot([line([
    { chars: '界', width: 2 }, { chars: '', width: 0 },
    { chars: '😀', width: 2 }, { chars: '', width: 0 },
    'e\u0301', ' ',
  ])]);
  assert.equal(result.text, '界😀e\u0301 ');
  assert.equal(result.truncated, false);
});

test('alternate buffer metadata identifies the parsed buffer being read', () => {
  const { result } = snapshot([line(['a'])], 'alternate');
  assert.equal(result.bufferType, 'alternate');
  assert.equal(result.text, 'a');
});

test('unknown buffer types and unsafe lengths are rejected rather than guessed', () => {
  const unknown = fixture([], 'future-buffer');
  assert.throws(() => readOutput(unknown.terminal), /buffer is unavailable/);
  const invalid = fixture([]);
  invalid.terminal.buffer.active.length = Number.MAX_SAFE_INTEGER + 1;
  assert.throws(() => readOutput(invalid.terminal), /size is unavailable/);
});

test('the row cap keeps the newest 200 rows in chronological order', () => {
  const rows = Array.from({ length: 205 }, (_, index) => line(Array.from(String(index))));
  rows[5].isWrapped = true;
  const { result } = snapshot(rows);
  assert.equal(result.text, Array.from({ length: 200 }, (_, index) => String(index + 5)).join('\n'));
  assert.equal(result.rowsRead, 200);
  assert.equal(result.rowsAvailable, 205);
  assert.equal(result.startsWrapped, true);
  assert.equal(result.truncated, true);
  assert.equal(result.columnsTruncated, false);
});

test('the column cap limits visits and reports omitted columns', () => {
  const { result, stats } = snapshot([line(Array(300).fill('x'))]);
  assert.equal(result.text, 'x'.repeat(256));
  assert.equal(stats.cellVisits, 256);
  assert.equal(result.columnsTruncated, true);
  assert.equal(result.truncated, true);
});

test('a wide character crossing the column cap is not partially emitted', () => {
  const cells = Array(255).fill('x');
  cells.push({ chars: '界', width: 2 }, { chars: '', width: 0 });
  const { result, stats } = snapshot([line(cells)]);
  assert.equal(result.text, 'x'.repeat(255));
  assert.equal(stats.cellVisits, 256);
  assert.equal(result.columnsTruncated, true);
});

test('one adversarial combining cell is capped before any whole-row allocation', () => {
  const giantCell = 'a' + '\u0301'.repeat(2 * 1024 * 1024);
  const { result, stats } = snapshot([line([giantCell])]);
  assert.equal(result.text, giantCell.slice(0, 16384));
  assert.equal(result.text.length, 16384);
  assert.equal(stats.cellVisits, 1);
  assert.equal(result.rowsRead, 1);
  assert.equal(result.columnsTruncated, true);
  assert.equal(result.truncated, true);
});

test('a UTF-16 cap never splits an otherwise valid surrogate pair', () => {
  const { result } = snapshot([line(['a'.repeat(16383) + '😀tail'])]);
  assert.equal(result.text, 'a'.repeat(16383));
  assert.equal(result.text.length, 16383);
  assert.equal(result.columnsTruncated, true);
});

test('the hard-line separator fits inside the exact text budget', () => {
  const { result } = snapshot([line(['a']), line(['b'.repeat(16382)])]);
  assert.equal(result.text, 'a\n' + 'b'.repeat(16382));
  assert.equal(result.text.length, 16384);
  assert.equal(result.rowsRead, 2);
  assert.equal(result.truncated, false);
});

test('an older row is omitted when only its separator could fit', () => {
  const { result } = snapshot([line(['a']), line(['b'.repeat(16383)])]);
  assert.equal(result.text, 'b'.repeat(16383));
  assert.equal(result.rowsRead, 1);
  assert.equal(result.truncated, true);
  assert.equal(result.columnsTruncated, false);
});

test('soft wrapping consumes no extra separator at the exact text budget', () => {
  const { result } = snapshot([line(['a']), line(['b'.repeat(16383)], true)]);
  assert.equal(result.text, 'a' + 'b'.repeat(16383));
  assert.equal(result.text.length, 16384);
  assert.equal(result.rowsRead, 2);
  assert.equal(result.truncated, false);
});

test('an older surrogate pair that cannot fit does not invent a blank line', () => {
  const { result } = snapshot([line(['😀']), line(['b'.repeat(16382)])]);
  assert.equal(result.text, 'b'.repeat(16382));
  assert.equal(result.rowsRead, 2);
  assert.equal(result.truncated, true);
});

test('cell and text caps allow an exact final wide-cell continuation', () => {
  const cells = Array.from({ length: 256 }, (_, column) =>
    column % 2 === 0 ? { chars: '界', width: 2 } : { chars: '', width: 0 });
  const rows = Array.from({ length: 200 }, () => line(cells, true));
  const { result, stats } = snapshot(rows);
  assert.equal(stats.cellVisits, 32768);
  assert.equal(result.text.length, 16384);
  assert.equal(result.text, '界'.repeat(16384));
  assert.equal(result.rowsRead, 128);
  assert.equal(result.truncated, true);
  assert.equal(result.startsWrapped, true);
  assert.equal(result.columnsTruncated, false);
});

test('even control-heavy double-encoded callback JSON stays below 256 KiB', () => {
  const { result } = snapshot([line(['\u0000'.repeat(32768)])]);
  assert.equal(result.text.length, 16384);
  const callback = JSON.stringify(JSON.stringify(result));
  assert.ok(Buffer.byteLength(callback, 'utf8') <= 256 * 1024);
  assert.deepEqual(JSON.parse(JSON.parse(callback)), result);
});

test('JSON escaping also bounds quotes, backslashes and lone surrogates', () => {
  const text = '"\\\ud800\u0001'.repeat(8192);
  const { result } = snapshot([line([text])]);
  const callback = JSON.stringify(JSON.stringify(result));
  assert.ok(Buffer.byteLength(callback, 'utf8') <= 256 * 1024);
  assert.deepEqual(JSON.parse(JSON.parse(callback)), result);
});

test('a whole buffer beginning mid-wrap still reports partial history', () => {
  const { result } = snapshot([line(Array.from('continued'), true)]);
  assert.equal(result.text, 'continued');
  assert.equal(result.rowsRead, 1);
  assert.equal(result.rowsAvailable, 1);
  assert.equal(result.startsWrapped, true);
  assert.equal(result.truncated, true);
  assert.equal(result.columnsTruncated, false);
});

test('a 30-by-85 buffer with two written lines omits only unwritten padding', () => {
  const rows = Array.from({ length: 30 }, () => line(Array(85).fill('')));
  rows[0].cells.splice(0, 3, 'o', 'n', 'e');
  rows[1].cells.splice(0, 3, 't', 'w', 'o');
  const { result, stats } = snapshot(rows);
  assert.equal(result.text, 'one\ntwo');
  assert.equal(result.rowsRead, 30);
  assert.equal(result.rowsAvailable, 30);
  assert.equal(result.truncated, false);
  assert.equal(stats.cellVisits, 30 * 85);
});

test('a fully inspected blank viewport produces a genuinely empty snapshot', () => {
  const { result } = snapshot(Array.from({ length: 30 }, () => line(Array(85).fill(''))));
  assert.equal(result.text, '');
  assert.equal(result.rowsRead, 30);
  assert.equal(result.truncated, false);
  assert.equal(result.columnsTruncated, false);
});

test('unwritten indentation and interior gaps survive while hard-line padding does not', () => {
  const { result } = snapshot([line(['', '', 'a', '', '', 'b', '', ''])]);
  assert.equal(result.text, '  a  b');
  assert.equal(result.truncated, false);
});

test('written spaces in the newest row remain selectable output', () => {
  const { result } = snapshot([line(['a', '', '']), line([' ', ' ', ''])]);
  assert.equal(result.text, 'a\n  ');
  assert.equal(result.truncated, false);
});

test('all-null rows between written rows remain interior blank lines', () => {
  const { result } = snapshot([
    line(['a', '', '']),
    line(['', '', '']),
    line(['b', '', '']),
  ]);
  assert.equal(result.text, 'a\n\nb');
  assert.equal(result.rowsRead, 3);
  assert.equal(result.truncated, false);
});

test('unwritten spacing at a soft-wrap boundary is preserved', () => {
  const { result } = snapshot([line(['a', '', '']), line(['b', '', ''], true)]);
  assert.equal(result.text, 'a  b');
  assert.equal(result.truncated, false);
});

test('output below an upward-moved cursor is still included', () => {
  const f = fixture([line(['a', '', '']), line(['', '', '']), line(['z', '', ''])]);
  f.terminal.buffer.active.cursorY = 0;
  f.terminal.buffer.active.cursorX = 1;
  const result = readOutput(f.terminal);
  assert.equal(result.text, 'a\n\nz');
  assert.equal(result.rowsRead, 3);
  assert.equal(result.truncated, false);
});

test('skipped empty tail rows consume the 200-row scan budget', () => {
  const rows = Array.from({ length: 205 }, () => line(['', '', '']));
  rows[0] = line(['o', 'l', 'd']);
  const { result, stats } = snapshot(rows);
  assert.equal(result.text, '');
  assert.equal(result.rowsRead, 200);
  assert.equal(result.rowsAvailable, 205);
  assert.equal(result.truncated, true);
  assert.equal(result.columnsTruncated, false);
  assert.equal(stats.cellVisits, 600);
});

test('a column-capped null prefix is not guessed to be a blank row', () => {
  const cells = Array(300).fill('');
  cells[299] = 'x';
  const { result, stats } = snapshot([line(cells)]);
  assert.equal(result.text, ' '.repeat(256));
  assert.equal(result.rowsRead, 1);
  assert.equal(result.truncated, true);
  assert.equal(result.columnsTruncated, true);
  assert.equal(stats.cellVisits, 256);
});

test('cell visits spent skipping padding still stop at the exact cap', () => {
  const rows = Array.from({ length: 200 }, () => line(Array(200).fill('')));
  const { result, stats } = snapshot(rows);
  assert.equal(stats.cellVisits, 32768);
  assert.equal(result.rowsRead, 164);
  assert.equal(result.text, ' '.repeat(168));
  assert.equal(result.truncated, true);
  assert.equal(result.columnsTruncated, true);
});
