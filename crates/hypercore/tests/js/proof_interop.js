const Hypercore = require('hypercore')
const crypto = require('hypercore-crypto')
const c = require('compact-encoding')
const messages = require('hypercore/lib/messages')
const fs = require('fs')
const os = require('os')
const path = require('path')

function hex (b) { return Buffer.from(b).toString('hex') }
function emit (k, v) { console.log(`${k}=${v}`) }

const MODES = {
  COMPAT: { seed: 0, compat: true, isBlockKey: false },
  DEFAULT: { seed: 1, compat: false, isBlockKey: false },
  BLOCK: { seed: 2, compat: false, isBlockKey: true }
}

function options (mode, writable) {
  const encryptionKey = Buffer.from(Array.from({ length: 32 }, (_, i) => (i * 7 + 3) & 255))
  const opts = {
    compat: mode.compat,
    encryptionKey,
    isBlockKey: mode.isBlockKey
  }
  if (writable) opts.keyPair = crypto.keyPair(Buffer.alloc(32, mode.seed))
  return opts
}

async function source (name) {
  const mode = MODES[name]
  if (!mode) throw new Error(`Unknown mode ${name}`)
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hc-js-proof-src-'))
  const core = new Hypercore(dir, null, options(mode, true))
  try {
    await core.ready()
    await core.append([Buffer.from('alpha'), Buffer.alloc(0), Buffer.from('omega!')])
    const proof = await core.proof({
      block: { index: 0, nodes: 0 },
      upgrade: { start: 0, length: core.length }
    })
    if (core.manifest) proof.manifest = core.manifest
    const wire = c.encode(messages.wire.data, { request: 55, ...proof })
    emit('KEY', hex(core.key))
    emit('PROOF', hex(wire))
    emit('HEAD', `${core.length}:${core.byteLength}:${core.fork}:${core.signedLength}`)
    emit('BLOCK0', hex(await core.get(0)))
  } finally {
    await core.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
}

async function apply (name, keyHex, proofHex) {
  const mode = MODES[name]
  if (!mode) throw new Error(`Unknown mode ${name}`)
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hc-js-proof-dst-'))
  const core = new Hypercore(dir, Buffer.from(keyHex, 'hex'), options(mode, false))
  try {
    await core.ready()
    const data = c.decode(messages.wire.data, Buffer.from(proofHex, 'hex'))
    delete data.request
    const applied = await core.applyProof(data)
    emit('APPLIED', applied ? '1' : '0')
    emit('HEAD', `${core.length}:${core.byteLength}:${core.fork}:${core.signedLength}`)
    emit('BLOCK0', hex(await core.get(0, { wait: false })))
  } finally {
    await core.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
}

;(async () => {
  const [command, name, keyHex, proofHex] = process.argv.slice(2)
  if (command === 'source') return source(name)
  if (command === 'apply') return apply(name, keyHex, proofHex)
  throw new Error('Usage: proof_interop.js source MODE | apply MODE KEYHEX PROOFHEX')
})().catch(err => {
  console.error(err && err.stack ? err.stack : err)
  process.exitCode = 1
})
