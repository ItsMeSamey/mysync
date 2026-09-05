# Hypercore 11.35.2 compatibility delta

At the time of this delta, the JavaScript oracle was pinned to `hypercore@11.35.2` and
`hypercore-storage@3.2.1`.

## Hypercore 11.35.1 to 11.35.2

The published package changes only `package.json` and `lib/replicator.js`.
There are no changes to wire messages, compact encodings, capability hashes,
proofs, encryption, Noise, or Protomux framing.

The replicator change rejects or ignores new range, push, data-error, and
background-update work after closing begins. Rust mirrors that observable
boundary by dropping late replication messages once a shared core is closing.
It does not reproduce JavaScript implementation details that cannot occur in
the synchronous Rust scheduler.

## Hypercore Storage 3.2.0 to 3.2.1

The resolved storage release changes group-record writes and deletes from the
incorrect `dataPointer` to `corePointer`. Rust follows the corrected 3.2.1
layout. A same-directory differential writes a group in Rust, reopens it in
Rust, and then verifies it with JavaScript.

The prior defects are not compatibility requirements. Wire compatibility is
defined by successful interoperability with the corrected current release.
