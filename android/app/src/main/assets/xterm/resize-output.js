/* Cursor-preserving resize for this app's non-PTY output display. */
(function (root) {
  'use strict';

  // Pinned to the Buffer/BufferLine/CircularList interface in the shipped xterm
  // bundle (fa7dceda41a9b53fe8ac1c306e554dd093bbeb49087ca12cd64549a2dd3dccba).
  // Upstream reflowCursorLine moves cells but deliberately does not move cursors.
  function capture(buffer, row, column, columns) {
    if (row < 0 || row >= buffer.lines.length) return null;
    let first = row;
    while (first > 0 && buffer.lines.get(first).isWrapped) first--;
    let last = row;
    while (last + 1 < buffer.lines.length && buffer.lines.get(last + 1).isWrapped) last++;
    const lines = [];
    for (let y = first; y <= last; y++) lines.push(buffer.lines.get(y));
    const lengths = lines.map((line, index) => {
      if (index === lines.length - 1) return Math.max(line.getTrimmedLength(), index === row - first ? column : 0);
      const wideGap = !line.hasContent(buffer._cols - 1) && line.getWidth(buffer._cols - 1) === 1 &&
        lines[index + 1].getWidth(0) === 2;
      return buffer._cols - (wideGap ? 1 : 0);
    });
    let offset = Math.min(column, lengths[row - first]);
    for (let y = 0; y < row - first; y++) offset += lengths[y];
    let x = 0;
    let y = 0;
    let remaining = offset;
    let found = false;
    for (let index = 0; index < lines.length && !found; index++) {
      for (let cell = 0; cell < lengths[index];) {
        const width = Math.max(1, lines[index].getWidth(cell));
        if (remaining === 0 && column === buffer._cols && x === columns) { found = true; break; }
        if (x + width > columns) { y++; x = 0; }
        if (remaining < width) { x += remaining; found = true; break; }
        remaining -= width;
        x += width;
        cell += width;
      }
    }
    return { first, row: y, column: x, lines, source: lines[row - first], sourceColumn: column,
      destination: columns > buffer._cols ? lines[y] : null };
  }

  function reflowPreservingCursor(buffer, columns, rows, cursorRow, cursorX, savedX, reflow) {
      const cursor = capture(buffer, cursorRow, cursorX, columns);
      const saved = capture(buffer, buffer.savedY, savedX, columns);
      const anchors = [cursor, saved].filter(Boolean);
      const groups = new Map();
      for (const anchor of anchors) {
        let group = groups.get(anchor.first);
        if (!group) groups.set(anchor.first, group = { lines: anchor.lines, packed: false, sources: new Map(), destinations: new Map() });
        if (anchor.sourceColumn > anchor.source.getTrimmedLength()) {
          group.sources.set(anchor.source, Math.max(group.sources.get(anchor.source) || 0, anchor.sourceColumn));
          if (anchor.destination) group.destinations.set(anchor.destination,
            Math.max(group.destinations.get(anchor.destination) || 0, anchor.column));
        }
      }
      const properties = [];
      const listeners = [];
      try {
        for (const group of groups.values()) {
          if (!group.sources.size) continue;
          for (const line of group.lines) {
            const descriptor = Object.getOwnPropertyDescriptor(line, 'getTrimmedLength');
            const trimmedLength = line.getTrimmedLength;
            properties.push({ line, name: 'getTrimmedLength', descriptor });
            line.getTrimmedLength = function () {
              const floor = (group.packed ? group.destinations : group.sources).get(this) || 0;
              return Math.max(trimmedLength.call(this), floor);
            };
            if (columns > buffer._cols) {
              // Larger reflow clears its final destination immediately before
              // removing empty rows. At that boundary only the destination's
              // virtual tail must remain, not the obsolete source row's tail.
              const descriptor = Object.getOwnPropertyDescriptor(line, 'replaceCells');
              const replaceCells = line.replaceCells;
              properties.push({ line, name: 'replaceCells', descriptor });
              line.replaceCells = function (...args) {
                const result = replaceCells.apply(this, args);
                group.packed = true;
                return result;
              };
            }
          }
        }
        // Native insert events omit rows discarded during reflow. Compute the
        // complete destination layout before trimming, including those rows.
        let mappedRow = 0;
        for (let first = 0; first < buffer.lines.length;) {
          let last = first;
          while (last + 1 < buffer.lines.length && buffer.lines.get(last + 1).isWrapped) last++;
          const end = capture(buffer, last, buffer.lines.get(last).getTrimmedLength(), columns);
          for (const anchor of anchors) if (anchor.first === first) anchor.newFirst = mappedRow;
          mappedRow += end.row + 1;
          first = last + 1;
        }
        listeners.push(buffer.lines.onTrim(amount => {
          for (const anchor of anchors) anchor.newFirst -= amount;
        }));
        const result = reflow.call(buffer, columns, rows);
        if (cursor) {
          const absolute = cursor.newFirst + cursor.row;
          if (absolute < buffer.ybase || absolute >= buffer.ybase + rows || absolute >= buffer.lines.length) {
            throw new Error('Terminal resize lost the output cursor');
          }
          buffer.x = cursor.column;
          buffer.y = absolute - buffer.ybase;
        }
        if (saved) {
          buffer.savedY = Math.max(0, saved.newFirst + saved.row);
          buffer.savedX = saved.column;
        }
        return result;
      } finally {
        for (const listener of listeners) listener.dispose();
        for (const { line, name, descriptor } of properties) {
          if (descriptor) Object.defineProperty(line, name, descriptor);
          else delete line[name];
        }
      }
  }

  function resizeExtent(buffer, columns) {
    const cursorRow = buffer.ybase + buffer.y;
    let lastContent = cursorRow;
    for (let row = buffer.lines.length - 1; row > cursorRow; row--) {
      if (buffer.lines.get(row).getTrimmedLength() > 0) { lastContent = row; break; }
    }
    // A saved cursor may sit in unwritten cells beyond both visible text and the
    // live cursor. Its protected virtual tail participates in native reflow too.
    const saved = capture(buffer, buffer.savedY, buffer.savedX, columns);
    if (saved) lastContent = Math.max(lastContent, buffer.savedY);
    if (columns === buffer._cols) return { lastContent, followingRows: lastContent - cursorRow };
    const cursor = capture(buffer, cursorRow, buffer.x, columns);
    const end = capture(buffer, lastContent, Math.max(buffer.lines.get(lastContent).getTrimmedLength(),
      lastContent === cursorRow ? buffer.x : 0), columns);
    let mapped = 0;
    let cursorMapped;
    let endMapped;
    let savedMapped = 0;
    for (let first = 0; first <= lastContent;) {
      let last = first;
      while (last + 1 < buffer.lines.length && buffer.lines.get(last + 1).isWrapped) last++;
      const tail = capture(buffer, last, buffer.lines.get(last).getTrimmedLength(), columns);
      if (cursor.first === first) cursorMapped = mapped + cursor.row;
      if (end.first === first) endMapped = mapped + end.row;
      if (saved?.first === first) savedMapped = mapped + saved.row;
      mapped += Math.max(tail.row + 1, cursor.first === first ? cursor.row + 1 : 0,
        saved?.first === first ? saved.row + 1 : 0);
      first = last + 1;
    }
    return { lastContent, followingRows: Math.max(endMapped, savedMapped, cursorMapped) - cursorMapped };
  }

  function centeralPreserveOutputOnResize(terminal) {
    const resize = terminal.resize;
    const state = { pending: false };
    terminal.resize = function (columns, rows) {
      const buffer = this._core?._bufferService?.buffers?.normal;
      if (!buffer || typeof buffer.lines?.onTrim !== 'function' || typeof buffer._cols !== 'number' ||
          typeof buffer._reflow !== 'function') {
        throw new Error('The bundled terminal resize interface changed');
      }
      if (columns === buffer._cols && rows === buffer._rows) {
        state.pending = false;
        return resize.call(this, columns, rows);
      }
      if (!buffer._isReflowEnabled || !this.options.reflowCursorLine || !buffer.lines.length) {
        return resize.call(this, columns, rows);
      }
      const extent = resizeExtent(buffer, columns);
      // A normal terminal has history above the screen, not a hidden suffix
      // below it. Keep the existing grid pannable until cursor plus later
      // output can fit; never discard that output to force a smaller grid.
      if (extent.followingRows >= rows) { state.pending = true; return; }
      const descriptor = Object.getOwnPropertyDescriptor(buffer, '_reflow');
      const reflow = buffer._reflow;
      const cursorX = buffer.x;
      const cursorRow = buffer.ybase + buffer.y;
      const savedX = buffer.savedX;
      let trimmed = 0;
      const listener = buffer.lines.onTrim(amount => { trimmed += amount; });
      // Native resize treats rows after y as disposable blank padding. Use the
      // actual end of content for that bookkeeping, then restore the real cursor.
      buffer.y = extent.lastContent - buffer.ybase;
      buffer._reflow = function (columns, rows) {
        if (columns === this._cols) {
          const result = reflow.call(this, columns, rows);
          this.x = cursorX;
          this.y = cursorRow - trimmed - this.ybase;
          this.savedX = savedX;
          return result;
        }
        return reflowPreservingCursor(this, columns, rows, cursorRow - trimmed, cursorX, savedX, reflow);
      };
      try {
        const result = resize.call(this, columns, rows);
        state.pending = false;
        return result;
      } finally {
        listener.dispose();
        if (descriptor) Object.defineProperty(buffer, '_reflow', descriptor);
        else delete buffer._reflow;
      }
    };
    return state;
  }

  if (typeof module === 'object' && module.exports) module.exports = centeralPreserveOutputOnResize;
  else root.centeralPreserveOutputOnResize = centeralPreserveOutputOnResize;
})(typeof globalThis === 'object' ? globalThis : this);
