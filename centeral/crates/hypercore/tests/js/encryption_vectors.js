const Hypercore = require('hypercore')
const crypto = require('hypercore-crypto')
const c = require('compact-encoding')
const messages = require('hypercore/lib/messages')
const fs = require('fs')
const os = require('os')
const path = require('path')
function hex (b) { return Buffer.from(b).toString('hex') }
function emit (k, v) { console.log(`${k}=${v}`) }
function wireProof (request, proof) { return c.encode(messages.wire.data, { request, ...proof }) }

;(async () => {
  const encryptionKey = Buffer.from(Array.from({ length: 32 }, (_, i) => (i * 7 + 3) & 255))
  const modes = [
    ['COMPAT', 0, true, false],
    ['DEFAULT', 1, false, false],
    ['BLOCK', 2, false, true]
  ]
  for (const [name, seedByte, compat, isBlockKey] of modes) {
    const keyPair = crypto.keyPair(Buffer.alloc(32, seedByte))
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hc-js-enc-'))
    const core = new Hypercore(dir, null, { keyPair, compat, encryptionKey, isBlockKey })
    await core.ready()
    await core.append([Buffer.from('alpha'), Buffer.alloc(0), Buffer.from('omega!')])
    emit(`${name}_PUBLIC`, hex(keyPair.publicKey))
    emit(`${name}_KEY`, hex(core.key))
    emit(`${name}_TREE`, hex(await core.treeHash()))
    emit(`${name}_HEAD`, `${core.length}:${core.byteLength}:${core.core.state.byteLength}:${core.padding}`)
    for (let i = 0; i < core.length; i++) {
      emit(`${name}_RAW_${i}`, hex(await core.get(i, { raw: true, decrypt: false })))
      emit(`${name}_PLAIN_${i}`, hex(await core.get(i)))
    }
    for (const bytes of [0, 4, 5, 6, 11]) {
      const seek = await core.seek(bytes, { wait: false })
      emit(`${name}_SEEK_${bytes}`, seek === null ? '-' : `${seek[0]}:${seek[1]}`)
    }
    const proof = await core.proof({ block: { index: 1, nodes: 0 }, upgrade: { start: 0, length: core.length } })
    emit(`${name}_PROOF`, hex(wireProof(20 + seedByte, proof)))
    await core.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})().catch(err => { console.error(err && err.stack ? err.stack : err); process.exitCode = 1 })
