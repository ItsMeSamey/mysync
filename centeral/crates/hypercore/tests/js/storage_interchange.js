'use strict'

const Hypercore = require('hypercore')
const crypto = require('hypercore-crypto')
const fs = require('fs')
const path = require('path')

async function main () {
  const [mode, directory, keyHex] = process.argv.slice(2)
  const key = keyHex ? Buffer.from(keyHex, 'hex') : null
  if (mode === 'utility-verify-deleted') {
    const HypercoreStorage = require('hypercore-storage')
    const store = new HypercoreStorage(directory)
    await store.ready()
    const discoveryKey = require('hypercore-crypto').discoveryKey(key)
    process.stdout.write(JSON.stringify({
      has: await store.hasCore(discoveryKey),
      auth: await store.getAuth(discoveryKey),
      info: await store.getInfo(discoveryKey)
    }) + '\n')
    await store.close()
    return
  }
  const options = mode === 'recovery-create'
    ? { keyPair: crypto.keyPair(Buffer.alloc(32, 0x72)) }
    : {}
  const core = new Hypercore(directory, key, options)
  await core.ready()

  if (mode === 'create') {
    await core.append([Buffer.from('js-zero'), Buffer.from('js-one')])
    process.stdout.write(`${core.key.toString('hex')}\n`)
  } else if (mode === 'recovery-create') {
    await core.append(Buffer.from('recovery-block'))
    process.stdout.write(`${core.key.toString('hex')}\n`)
  } else if (mode === 'recovery-verify') {
    const value = await core.get(0)
    process.stdout.write(JSON.stringify({
      value: value.toString(),
      recovering: core.recovering > 0,
      marker: fs.existsSync(path.join(directory, 'db', 'RECOVERING'))
    }) + '\n')
  } else if (mode === 'verify-rust-append') {
    const blocks = await Promise.all([core.get(0), core.get(1), core.get(2)])
    if (blocks.map(block => block.toString()).join(',') !== 'js-zero,js-one,rust-two') {
      throw new Error(`unexpected shared-directory blocks: ${blocks}`)
    }
    await core.append(Buffer.from('js-three'))
    process.stdout.write(`${core.length}\n`)
  } else if (mode === 'named-create') {
    const named = core.session({ name: 'branch' })
    await named.ready()
    await named.append(Buffer.from('js-named-four'))
    const rx = named.state.storage.read()
    const pagePromise = rx.getBitfieldPage(0)
    rx.tryFlush()
    const page = await pagePromise
    process.stdout.write(`${named.length} ${page === null ? 'missing' : 'present'}\n`)
    await named.close()
  } else if (mode === 'named-verify-rust') {
    const named = core.session({ name: 'branch' })
    await named.ready()
    const blocks = await Promise.all([named.get(4), named.get(5)])
    if (blocks.map(block => block.toString()).join(',') !== 'js-named-four,rust-named-five') {
      throw new Error(`unexpected named-session blocks: ${blocks}`)
    }
    const rx = named.state.storage.read()
    const pagePromise = rx.getBitfieldPage(0)
    rx.tryFlush()
    const page = await pagePromise
    process.stdout.write(`${named.length} ${page === null ? 'missing' : 'present'}\n`)
    await named.close()
  } else if (mode === 'atom-create') {
    const atom = core.state.storage.createAtom()
    const atomic = core.session({ atom })
    await atomic.ready()
    await atomic.append(Buffer.from('js-atom-four'))
    if (core.length !== 4) throw new Error('atom leaked before flush')
    await atom.flush()
    const value = await core.get(4)
    if (!value || value.toString() !== 'js-atom-four') throw new Error('atom did not publish')
    process.stdout.write(`${core.length}\n`)
    await atomic.close()
  } else if (mode === 'atom-verify-rust') {
    const blocks = await Promise.all([core.get(4), core.get(5)])
    if (blocks.map(block => block.toString()).join(',') !== 'js-atom-four,rust-atom-five') {
      throw new Error(`unexpected atomic blocks: ${blocks}`)
    }
    process.stdout.write(`${core.length}\n`)
  } else if (mode === 'group-verify-rust') {
    const group = core.core.header.group
    if (!group || !group.key) throw new Error('Rust group record was not visible to JS')
    process.stdout.write(`${group.key.toString('hex')}\n`)
  } else if (mode === 'utility-create') {
    await core.append([Buffer.from('utility-zero'), Buffer.from('utility-one')])
    const store = core.core.db
    const seedA = Buffer.alloc(32, 0x11)
    const seedB = Buffer.alloc(32, 0x22)
    const firstSeed = await store.setSeed(seedA)
    const retainedSeed = await store.setSeed(seedB, { overwrite: false })
    const firstDefault = await store.setDefaultDiscoveryKey(core.discoveryKey)
    const retainedDefault = await store.setDefaultDiscoveryKey(Buffer.alloc(32, 0x33), { overwrite: false })
    const auth = await store.getAuth(core.discoveryKey)
    const info = await store.getInfo(core.discoveryKey)
    const keys = []
    for await (const discoveryKey of store.createDiscoveryKeyStream()) keys.push(discoveryKey.toString('hex'))
    await store.setRecovering()
    const recovered = await store.getInfo(core.discoveryKey)
    await store.compact()
    process.stdout.write(JSON.stringify({
      key: core.key.toString('hex'),
      discoveryKey: core.discoveryKey.toString('hex'),
      firstSeed: firstSeed.toString('hex'),
      retainedSeed: retainedSeed.toString('hex'),
      firstDefault: firstDefault.toString('hex'),
      retainedDefault: retainedDefault.toString('hex'),
      has: await store.hasCore(core.discoveryKey),
      authKey: auth.key.toString('hex'),
      authDiscoveryKey: auth.discoveryKey.toString('hex'),
      length: info.head.length,
      fork: info.head.fork,
      contiguousLength: info.hints.contiguousLength,
      recovering: recovered.hints.recovering > 0,
      keys
    }) + '\n')
  } else if (mode === 'migration-verify') {
    const blocks = await Promise.all([core.get(0), core.get(1)])
    const info = await core.core.db.getInfo(core.discoveryKey)
    process.stdout.write(JSON.stringify({
      blocks: blocks.map(block => block.toString()),
      length: core.length,
      version: info.core.version
    }) + '\n')
  } else if (mode === 'utility-verify-rust') {
    const store = core.core.db
    const info = await store.getInfo(core.discoveryKey)
    process.stdout.write(JSON.stringify({
      seed: (await store.getSeed()).toString('hex'),
      defaultDiscoveryKey: (await store.getDefaultDiscoveryKey()).toString('hex'),
      has: await store.hasCore(core.discoveryKey),
      length: info.head.length,
      recovering: info.hints.recovering > 0
    }) + '\n')
  } else {
    throw new Error(`unknown mode: ${mode}`)
  }
  await core.close()
}

main().catch(error => {
  process.stderr.write(`${error.stack || error}\n`)
  process.exitCode = 1
})
