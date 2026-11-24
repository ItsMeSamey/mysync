'use strict'

const fs = require('fs')
const os = require('os')
const path = require('path')
const Hypercore = require('hypercore')
const Hyperbee = require('hyperbee')

;(async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hb-sub-'))
  const core = new Hypercore(dir)
  await core.ready()
  const bee = new Hyperbee(core, { keyEncoding: 'binary', valueEncoding: 'binary' })
  await bee.ready()
  const sub = bee.sub(Buffer.from('sub'), { keyEncoding: 'binary', valueEncoding: 'binary' })

  await bee.put(Buffer.from('outside'), Buffer.from('root'))
  const batch = sub.batch()
  await batch.put(Buffer.from('a'), Buffer.from('one'))
  await batch.put(Buffer.from('b'), Buffer.from('two'))
  await batch.flush()
  const version = sub.version
  const checkout = sub.checkout(version)
  await sub.put(Buffer.from('c'), Buffer.from('three'))

  const checkoutKeys = []
  for await (const entry of checkout.createReadStream()) checkoutKeys.push(entry.key.toString('hex'))
  const diff = []
  for await (const entry of sub.createDiffStream(version)) {
    diff.push({
      left: entry.left && entry.left.key.toString('hex'),
      right: entry.right && entry.right.key.toString('hex')
    })
  }
  const history = []
  for await (const entry of sub.createHistoryStream()) {
    history.push({ type: entry.type, key: entry.key.toString('hex') })
  }
  let watchError = null
  let getAndWatchError = null
  try { sub.watch() } catch (err) { watchError = err.message }
  try { await sub.getAndWatch(Buffer.from('a')) } catch (err) { getAndWatchError = err.message }

  process.stdout.write(JSON.stringify({
    version, checkoutKeys, diff, history, watchError, getAndWatchError
  }) + '\n')
  await bee.close()
  fs.rmSync(dir, { recursive: true, force: true })
})().catch(err => {
  console.error(err)
  process.exitCode = 1
})
