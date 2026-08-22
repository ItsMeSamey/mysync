const Hypercore = require('hypercore')
const c = require('compact-encoding')
const messages = require('hypercore/lib/messages')

const publicKey = Buffer.from(Array.from({ length: 32 }, (_, i) => i))
const encryptionKey = Buffer.from(Array.from({ length: 32 }, (_, i) => 255 - i))
const manifest = Hypercore.parseManifest({
  version: 1,
  signers: [{ publicKey }]
})
const key = Hypercore.key(manifest)

function hex(buf) {
  return Buffer.from(buf).toString('hex')
}

function emit(name, value) {
  process.stdout.write(`${name}=${value}\n`)
}

emit('VERSION', require('hypercore/package.json').version)
emit('MANIFEST', hex(c.encode(messages.manifest, manifest)))
emit('KEY', hex(key))
emit('DISCOVERY', hex(Hypercore.discoveryKey(key)))
emit('BLOCK_ENCRYPTION', hex(Hypercore.blockEncryptionKey(key, encryptionKey)))
emit('REQUEST', hex(c.encode(messages.wire.request, {
  id: 7,
  fork: 3,
  block: { index: 11, nodes: 2 },
  hash: null,
  seek: { bytes: 1234, padding: 8 },
  upgrade: { start: 4, length: 9 },
  manifest: true,
  priority: 5
})))
emit('REQUEST_EMPTY', hex(c.encode(messages.wire.request, {
  id: 0, fork: 0, block: null, hash: null, seek: null, upgrade: null, manifest: false, priority: 0
})))
emit('WANT', hex(c.encode(messages.wire.want, { start: 4096, length: 8192, any: true })))
emit('RANGE', hex(c.encode(messages.wire.range, { drop: true, start: 9, length: 17 })))

const nodeA = { index: 2, size: 5, hash: Buffer.alloc(32, 0x11) }
const nodeB = { index: 5, size: 9, hash: Buffer.alloc(32, 0x22) }
emit('HANDSHAKE', hex(c.encode(messages.wire.handshake, {
  seeks: true,
  capability: Buffer.from(Array.from({ length: 32 }, (_, i) => 31 - i))
})))
emit('CANCEL', hex(c.encode(messages.wire.cancel, { request: 123 })))
emit('DATA', hex(c.encode(messages.wire.data, {
  request: 7,
  fork: 3,
  block: { index: 11, value: Buffer.alloc(0), nodes: [nodeA] },
  hash: { index: 6, nodes: [nodeB] },
  seek: { bytes: 1234, nodes: [nodeA, nodeB] },
  upgrade: {
    start: 4,
    length: 9,
    nodes: [nodeB],
    additionalNodes: [nodeA],
    signature: Buffer.from([0xaa, 0xbb, 0xcc])
  },
  manifest
})))
emit('DATA_EMPTY', hex(c.encode(messages.wire.data, {
  request: 0, fork: 0, block: null, hash: null, seek: null, upgrade: null, manifest: null
})))
emit('NODATA', hex(c.encode(messages.wire.noData, { request: 77, reason: 2 })))
emit('NODATA_ZERO', hex(c.encode(messages.wire.noData, { request: 77, reason: 0 })))
emit('UNWANT', hex(c.encode(messages.wire.unwant, { start: 1024, length: 2048, any: false })))
emit('RANGE_ONE', hex(c.encode(messages.wire.range, { drop: false, start: 99, length: 1 })))
emit('BITFIELD', hex(c.encode(messages.wire.bitfield, { start: 32768, bitfield: new Uint32Array([0x12345678, 0x90abcdef, 0]) })))
emit('SYNC', hex(c.encode(messages.wire.sync, {
  fork: 4,
  length: 123,
  remoteLength: 117,
  canUpgrade: true,
  uploading: true,
  downloading: false,
  hasManifest: true,
  allowPush: true
})))
emit('SYNC_FALSE', hex(c.encode(messages.wire.sync, {
  fork: 0, length: 0, remoteLength: 0, canUpgrade: false, uploading: false,
  downloading: false, hasManifest: false, allowPush: false
})))
emit('REORG', hex(c.encode(messages.wire.reorgHint, { from: 123, to: 77, ancestors: 42 })))
emit('EXTENSION', hex(c.encode(messages.wire.extension, { name: 'compat-x', message: Buffer.from([0, 1, 2, 255]) })))
