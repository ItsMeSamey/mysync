# Local newline dispatch correction

This directory contains vte 0.15.0 from the existing crates.io package with
checksum a5924018406ce0063cd67f8e008104968b74b563ee1b85dde3ed1f7cb87d3dbd.
The upstream repository and revision are retained in Cargo.toml and
.cargo_vcs_info.json. Both original licenses are retained unchanged.

The local change in src/ansi.rs routes LF, VT and FF through Handler::newline.
Its default implementation delegates to linefeed, preserving existing handlers
that only implement linefeed. Alacritty's newline override observes its explicit
LINE_FEED_NEW_LINE mode, which legacy command streams require for bare LF.
ESC D (IND) and ESC E (NEL) retain their distinct existing dispatch paths.

Two focused dispatch tests accompany the correction. Upstream parser, UTF-8,
string-control and synchronized-output implementations remain unchanged;
existing upstream unsafe internals are neither changed nor expanded.

The existing Centeral embedded-terminal tests retain their original newline
assertions and add LNM versus IND/NEL and buffered/chunked control coverage.
No upstream version or dependency version is changed.
