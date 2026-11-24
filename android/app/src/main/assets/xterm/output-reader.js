/* Read parsed terminal cells without changing xterm input or accessibility options. */
(function (root) {
  'use strict';

  const MAX_ROWS = 200;
  const MAX_COLUMNS = 256;
  const MAX_CELL_VISITS = 32768;
  const MAX_TEXT_UNITS = 16384;

  function safePrefix(text, limit) {
    let end = Math.min(text.length, limit);
    if (end > 0 && end < text.length) {
      const last = text.charCodeAt(end - 1);
      const next = text.charCodeAt(end);
      if (last >= 0xd800 && last <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) end--;
    }
    return text.slice(0, end);
  }

  function centeralReadOutput(terminal) {
    const buffer = terminal.buffer.active;
    const bufferType = buffer.type;
    if (bufferType !== 'normal' && bufferType !== 'alternate') {
      throw new Error('Terminal output buffer is unavailable');
    }
    const rowsAvailable = buffer.length;
    if (!Number.isSafeInteger(rowsAvailable) || rowsAvailable < 0) {
      throw new Error('Terminal output size is unavailable');
    }

    const cell = rowsAvailable > 0 ? buffer.getNullCell() : null;
    const newestFirst = [];
    let rowsRead = 0; // Scanned rows, including completely inspected empty tail rows.
    let textUnits = 0;
    let cellVisits = 0;
    let columnsTruncated = false;
    let nextPhysicalWrapped = false;
    let nextPhysicalStartsWide = false;

    // Visit recent rows first. Skipping padding still consumes the row/cell
    // budgets, so an entirely blank buffer cannot cause an unbounded search.
    for (let rowIndex = rowsAvailable - 1;
      rowIndex >= 0 && rowsRead < MAX_ROWS;
      rowIndex--) {
      if (cellVisits >= MAX_CELL_VISITS || textUnits >= MAX_TEXT_UNITS) break;
      const newer = newestFirst[newestFirst.length - 1];
      const separatorUnits = newer && !newer.isWrapped ? 1 : 0;
      const rowBudget = MAX_TEXT_UNITS - textUnits - separatorUnits;
      if (rowBudget <= 0) break;

      const line = buffer.getLine(rowIndex);
      if (!line || !Number.isSafeInteger(line.length) || line.length < 0) {
        throw new Error('Terminal output row is unavailable');
      }
      rowsRead++;
      const isWrapped = Boolean(line.isWrapped);
      const columnLimit = Math.min(line.length, MAX_COLUMNS);
      const parts = [];
      let rowUnits = 0;
      let column = 0;
      let pendingPadding = 0;
      let hasWrittenCells = false;
      let textClipped = false;
      let startsWide = false;

      function append(text) {
        const part = safePrefix(text, rowBudget - rowUnits);
        if (part.length > 0) {
          parts.push(part);
          rowUnits += part.length;
        }
        if (part.length !== text.length) textClipped = true;
      }

      function flushPadding() {
        if (pendingPadding > 0) {
          append(' '.repeat(pendingPadding)); // At most MAX_COLUMNS spaces.
          pendingPadding = 0;
        }
      }

      for (; column < columnLimit; column++) {
        if (cellVisits >= MAX_CELL_VISITS) break;
        const current = line.getCell(column, cell);
        cellVisits++;
        if (!current) throw new Error('Terminal output cell is unavailable');
        const width = current.getWidth();
        if (column === 0) startsWide = width === 2;
        if (width === 0) continue; // Continuation of a wide character.
        if (width !== 1 && width !== 2) {
          throw new Error('Terminal output cell width is unavailable');
        }
        // Do not emit half of a wide character at the column cap.
        if (width === 2 && column + 1 >= columnLimit) break;
        const chars = current.getChars();
        if (chars === '' && width === 1) {
          pendingPadding++;
          continue;
        }
        hasWrittenCells = true; // A written U+0020 is content, not null padding.
        flushPadding();
        if (textClipped) break;
        append(chars);
        if (textClipped) break;
      }

      const fullyInspected = column === line.length;
      // Padding before a soft continuation is spacing within the logical line.
      // An uninspected suffix might also contain text: never trim on that guess.
      // A wide cell wrapping from the last column leaves one unwritten spacer.
      // Exclude only that spacer; written U+0020 and interior padding stay intact.
      if (fullyInspected && nextPhysicalWrapped && nextPhysicalStartsWide && pendingPadding > 0) pendingPadding--;
      if (nextPhysicalWrapped || !fullyInspected) flushPadding();
      if (!fullyInspected || textClipped) columnsTruncated = true;
      nextPhysicalWrapped = isWrapped;
      nextPhysicalStartsWide = startsWide;

      // Only a completely inspected, all-null newest tail row can disappear.
      // After content has been found, empty rows retain interior line breaks.
      if (newestFirst.length === 0 && fullyInspected && !hasWrittenCells) continue;
      // No prefix fits: retain the newer snapshot without inventing an empty row.
      if (textClipped && rowUnits === 0) break;
      newestFirst.push({ text: parts.join(''), isWrapped });
      textUnits += rowUnits + separatorUnits;
    }

    newestFirst.reverse();
    const text = newestFirst.map((row, index) =>
      (index > 0 && !row.isWrapped ? '\n' : '') + row.text
    ).join('');
    const startsWrapped = newestFirst.length > 0 && newestFirst[0].isWrapped;
    // Text is capped before JSON serialization. Even JSON.stringify applied
    // twice needs at most 7 ASCII bytes per UTF-16 unit, plus <512 metadata
    // bytes: 7 * 16384 + 512 = 115200, below the 256 KiB callback ceiling.
    return {
      text,
      bufferType,
      rowsRead,
      rowsAvailable,
      truncated: rowsRead < rowsAvailable || columnsTruncated || startsWrapped,
      startsWrapped,
      columnsTruncated,
    };
  }

  if (typeof module === 'object' && module.exports) module.exports = centeralReadOutput;
  if (root) root.centeralReadOutput = centeralReadOutput;
})(typeof window === 'undefined' ? null : window);
