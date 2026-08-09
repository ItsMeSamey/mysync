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
emit('WANT', hex(c.encode(messages.wire.want, { start: 4096, length: 8192, any: true })))
emit('RANGE', hex(c.encode(messages.wire.range, { drop: true, start: 9, length: 17 })))
