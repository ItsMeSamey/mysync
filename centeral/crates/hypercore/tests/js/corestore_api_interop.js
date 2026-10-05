'use strict'

const Corestore = require('corestore')
const Hypercore = require('hypercore')
const path = require('path')

async function collect (stream) {
  const out = []
  for await (const key of stream) out.push(key.toString('hex'))
  return out
}

async function main () {
  const [mode, directory] = process.argv.slice(2)

  if (mode === 'vectors') {
    const fixed = new Corestore(directory, {
      primaryKey: Buffer.alloc(32, 0x11),
      unsafe: true
    })
    await fixed.ready()
    const app = fixed.namespace('app')
    await app.ready()
    process.stdout.write(JSON.stringify({
      version: require('corestore/package.json').version,
      rootPublicKey: (await fixed.createKeyPair('alpha')).publicKey.toString('hex'),
      appNamespace: app.ns.toString('hex'),
      appPublicKey: (await app.createKeyPair('alpha')).publicKey.toString('hex')
    }) + '\n')
    await app.close()
    await fixed.close()
    return
  }

  if (mode === 'group-session') {
    const raw = new Hypercore(path.join(directory, 'raw'))
    await raw.ready()
    const rawGroup = Buffer.alloc(32, 0x71)
    const rawSession = raw.session({ group: rawGroup })
    await rawSession.ready()
    const rawHeaderGroup = raw.core.header.group

    const store = new Corestore(path.join(directory, 'store'))
    await store.ready()
    const first = store.get({ name: 'group-session' })
    await first.ready()
    const storeGroup = Buffer.alloc(32, 0x72)
    const second = store.get({ name: 'group-session', group: storeGroup })
    await second.ready()
    const storeHeaderGroup = second.core.header.group

    process.stdout.write(JSON.stringify({
      hypercoreVersion: require('hypercore/package.json').version,
      corestoreVersion: require('corestore/package.json').version,
      rawGroup: rawHeaderGroup && rawHeaderGroup.key.toString('hex'),
      corestoreGroup: storeHeaderGroup && storeHeaderGroup.key.toString('hex'),
      sameCore: first.core === second.core
    }) + '\n')

    await second.close()
    await first.close()
    await store.close()
    await rawSession.close()
    await raw.close()
    return
  }

  const store = new Corestore(directory)
  await store.ready()

  if (mode === 'create') {
    const root = store.get({ name: 'main' })
    const app = store.namespace('app')
    const namespaced = app.get({ name: 'main' })
    await Promise.all([root.ready(), app.ready(), namespaced.ready()])
    await root.append(Buffer.from('js-root-zero'))
    await namespaced.append(Buffer.from('js-app-zero'))

    process.stdout.write(JSON.stringify({
      version: require('corestore/package.json').version,
      rootKey: root.key.toString('hex'),
      appKey: namespaced.key.toString('hex'),
      appNamespace: app.ns.toString('hex'),
      all: await collect(store.list()),
      rootNamespace: await collect(store.list(Buffer.alloc(32))),
      appNamespaceList: await collect(store.list(app.ns))
    }) + '\n')

    await app.close()
  } else if (mode === 'verify-rust') {
    const root = store.get({ name: 'main' })
    const app = store.namespace('app')
    const namespaced = app.get({ name: 'main' })
    await Promise.all([root.ready(), app.ready(), namespaced.ready()])
    const rootValues = await Promise.all([root.get(0), root.get(1)])
    const appValues = await Promise.all([namespaced.get(0), namespaced.get(1)])
    process.stdout.write(JSON.stringify({
      rootKey: root.key.toString('hex'),
      appKey: namespaced.key.toString('hex'),
      rootValues: rootValues.map(value => value.toString()),
      appValues: appValues.map(value => value.toString()),
      all: await collect(store.list())
    }) + '\n')
    await app.close()
  } else {
    throw new Error(`unknown mode: ${mode}`)
  }

  await store.close()
}

main().catch(error => {
  process.stderr.write(`${error.stack || error}\n`)
  process.exitCode = 1
})
