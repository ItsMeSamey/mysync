# Local xterm.js integration

The vendored asset in app/src/main/assets/xterm/xterm.js carries a local
key-229 textarea-observation fix. That patch did not change the upstream version
or terminal options. The existing MIT LICENSE and copyright notices in that directory
are retained.

- Original bundle SHA-256:
  14903579ff54664cd72f8e8699e6961a6272c21863ec1c3b118cdc8af5d4a972
- Patched bundle SHA-256:
  fa7dceda41a9b53fe8ac1c306e554dd093bbeb49087ca12cd64549a2dd3dccba

An actual Android Gboard trace showed café correction as deleteContentBackward
followed by insertText, each wrapped in key 229. Two deferred CompositionHelper
callbacks read the final value and emitted the whole word plus its last character.
A further no-edit 229 read the textarea after Enter cleared it and emitted DEL.

The patch gives one observation an explicit baseline and cancellable timer.
Supported noncomposing input events settle it immediately; keyup and subsequent
keydown retire it before other key handling. Composition start and paste settle
prior text; blur and listener disposal cancel. A stale callback checks identity
before reading the textarea. Ownership can remain through multiple input events
within one key cycle. Exact ASCII suffix multi-delete emits the corresponding
number of DEL characters; broader legacy replacement semantics are unchanged.

The Node regression in app/src/test/js/terminal-ime-bundled.test.js uses the actual
bundled classes through a test-only webpack export, with the captured Gboard
sequence in fixtures/gboard-cafe-17s.json. It tests both the original failure and
the patched byte stream; the exact original bundle and MIT license are included as test fixtures, so
the default test command also works in an applied checkout. The harness does not replace real Android/Gboard testing.

This is not a general remote-line editor: single-event replacement, interior
selection editing and arbitrary Unicode grapheme deletion remain outside the
demonstrated correction. When refreshing xterm, verify or upstream the fix and
update both input and output-reader bundle hash assertions.

## Output resize adapter

The Android output page enables `reflowCursorLine` and installs the readable
`resize-output.js` adapter on its own terminal instance. The vendor bundle above
is unchanged by this integration. Without cursor-line reflow, narrowing an
unfinished line discards cells; enabling it alone moves cells without moving the
live cursor, so subsequent output overwrites or adds gaps.

The adapter maps live and saved cursor positions through logical wrapped lines,
including wide cells, unwritten cursor tails and scrollback trimming. It uses
the private `Buffer`, `BufferLine` and `CircularList` interfaces in the exact
bundle pinned above. Temporary instance hooks are synchronous and restored in
`finally`; it neither patches global prototypes nor writes/replays output bytes.
Review these private interfaces and rerun the bundled regressions before any
xterm upgrade; matching public options alone is insufficient.

If a narrower or shorter grid cannot retain the live cursor and the content or
saved cursor after it, resizing is deferred. The existing grid remains available
through both axes of container scrolling. Ordinary output schedules another fit
without delaying the consumed acknowledgment; a compatible viewport or later
cursor position allows resizing again. This is an output-only display: native
Command entry keeps input/IME ownership, and Tab/Shift+Tab can leave the output.

`terminal-output-reader-bundled.test.js` exercises the shipped initialization,
parser, adapter and page callback wiring, including suffix retention, cursor
continuation, alternate-buffer return, deferred recovery and byte/ACK identity.
Browser geometry in its page harness is simulated. Connected-device checks are
still required for actual touch panning, selection, IME resizing and focus.
