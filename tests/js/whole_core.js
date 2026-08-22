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
  const keyPair = crypto.keyPair(Buffer.alloc(32, 7))
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hc-js-whole-'))
  const core = new Hypercore(dir, null, { keyPair })
  await core.ready()

  const blocks = [Buffer.alloc(0), Buffer.from('hello'), Buffer.from('world!'), Buffer.from([0, 1, 2, 255]), Buffer.from('終')]
  await core.append(blocks)
  emit('PUBLIC', hex(keyPair.publicKey))
  emit('KEY', hex(core.key))
  emit('MANIFEST', hex(c.encode(messages.manifest, core.manifest)))
  emit('HEAD', `${core.length}:${core.byteLength}:${core.fork}:${core.signedLength}`)
  for (let length = 0; length <= core.length; length++) emit(`TREE_${length}`, hex(await core.treeHash(length)))
  for (const bytes of [0, 1, 4, 5, 7, core.byteLength]) {
    const seek = await core.seek(bytes, { wait: false })
    emit(`SEEK_${bytes}`, seek === null ? '-' : `${seek[0]}:${seek[1]}`)
  }
  emit('PROOF_BLOCK', hex(wireProof(9, await core.proof({ block: { index: 2, nodes: 0 }, upgrade: { start: 0, length: core.length } }))))

  await core.truncate(2)
  await core.append([Buffer.from('forked'), Buffer.alloc(0), Buffer.from('tail')])
  emit('FORK_HEAD', `${core.length}:${core.byteLength}:${core.fork}:${core.signedLength}`)
  emit('FORK_TREE', hex(await core.treeHash()))
  emit('FORK_PROOF', hex(wireProof(11, await core.proof({ block: { index: 3, nodes: 0 }, upgrade: { start: 0, length: core.length } }))))

  await core.close()
  emit('CLOSED_HEAD', `${core.length}:${core.byteLength}:${core.fork}:${core.signedLength}:${core.contiguousLength}:${core.remoteContiguousLength}:${core.recovering}:${core.writable}`)
  fs.rmSync(dir, { recursive: true, force: true })
})().catch(err => {
  console.error(err && err.stack ? err.stack : err)
  process.exitCode = 1
})
