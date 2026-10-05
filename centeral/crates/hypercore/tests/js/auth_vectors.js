const c = require('compact-encoding')
const messages = require('hypercore/lib/messages')
const multisig = require('hypercore/lib/multisig')

function hex (b) { return Buffer.from(b).toString('hex') }
function emit (k, v) { console.log(`${k}=${v}`) }
function signer (namespaceByte, keyByte) {
  return {
    signature: 'ed25519',
    namespace: Buffer.alloc(32, namespaceByte),
    publicKey: Buffer.alloc(32, keyByte)
  }
}
function manifestHex (m) { return hex(c.encode(messages.manifest, m)) }

const v0single = {
  version: 0,
  hash: 'blake2b',
  allowPatch: false,
  quorum: 1,
  signers: [signer(2, 3)],
  prologue: null,
  linked: null,
  userData: null
}
const v0prologue = {
  version: 0,
  hash: 'blake2b',
  allowPatch: false,
  quorum: 0,
  signers: [],
  prologue: { hash: Buffer.alloc(32, 7), length: 123 },
  linked: null,
  userData: null
}
const v0multi = {
  version: 0,
  hash: 'blake2b',
  allowPatch: true,
  quorum: 2,
  signers: [signer(4, 5), signer(6, 7)],
  prologue: null,
  linked: null,
  userData: null
}
const v2 = {
  version: 2,
  hash: 'blake2b',
  allowPatch: true,
  quorum: 2,
  signers: [signer(8, 9), signer(10, 11)],
  prologue: { hash: Buffer.alloc(32, 12), length: 7 },
  linked: [Buffer.alloc(32, 13), Buffer.alloc(32, 14)],
  userData: Buffer.from([0, 1, 2, 255])
}
emit('MANIFEST_V0_SINGLE', manifestHex(v0single))
emit('MANIFEST_V0_PROLOGUE', manifestHex(v0prologue))
emit('MANIFEST_V0_MULTI', manifestHex(v0multi))
emit('MANIFEST_V2', manifestHex(v2))

const a = { index: 2, size: 4, hash: Buffer.alloc(32, 1) }
const b = { index: 5, size: 8, hash: Buffer.alloc(32, 2) }
const inputs = [
  { signer: 0, signature: Buffer.alloc(64, 3), patch: 2, nodes: [a, b] },
  { signer: 1, signature: Buffer.alloc(64, 4), patch: 1, nodes: [b] }
]
emit('MULTISIG', hex(multisig.assemble(inputs)))
emit('MULTISIG_V0', hex(multisig.assemblev0(inputs)))
emit('SIGNABLE_2_OF_4', String(multisig.signableLength([1, 9, 5, 7], 2)))
emit('SIGNABLE_ZERO_QUORUM', String(multisig.signableLength([1, 9, 5, 7], 0)))
emit('SIGNABLE_TOO_MANY', String(multisig.signableLength([1, 9], 3)))
