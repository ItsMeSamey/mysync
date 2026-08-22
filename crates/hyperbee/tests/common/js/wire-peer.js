import fs from 'fs'
import net from 'net'
import os from 'os'
import path from 'path'
import Hyperbee from 'hyperbee'
import Hypercore from 'hypercore'

const mode = process.argv[2]
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'hyperbee-rust-wire-'))
const key = mode === 'reader' ? Buffer.from(process.argv[3], 'hex') : null
const core = new Hypercore(directory, key, { sparse: mode === 'reader' })
const bee = new Hyperbee(core, { extension: true })
await bee.ready()

if (mode === 'writer') {
  const batch = bee.batch()
  for (let i = 0; i < 96; i++) {
    const key = Buffer.from(`key-${i.toString().padStart(3, '0')}`)
    await batch.put(key, Buffer.from(`value-${i}`))
  }
  await batch.put(Buffer.from([0]), Buffer.alloc(0))
  await batch.put(Buffer.from([0, 255]), Buffer.from([0, 1, 255]))
  await batch.put(Buffer.from([255]), Buffer.from([255, 0]))
  await batch.flush()
  await bee.del(Buffer.from('key-010'))
  await bee.put(Buffer.from('key-050'), Buffer.from('replacement'))
  const onmessage = bee.extension.onmessage.bind(bee.extension)
  let appendedLive = false
  bee.extension.onmessage = (message, from) => {
    process.stdout.write('extension-request\n')
    onmessage(message, from)
    if (!appendedLive) {
      appendedLive = true
      bee.put(Buffer.from('live-key'), Buffer.from('live-value')).then(() => {
        process.stdout.write('live-appended\n')
      }).catch(fail)
    }
  }
}

const server = net.createServer(socket => {
  const replication = core.replicate(false, { live: true })
  socket.pipe(replication).pipe(socket)
  replication.on('error', fail)

  if (mode === 'reader') {
    waitForVersion().then(() => Promise.all([
      bee.get(Buffer.from('key-000')),
      bee.get(Buffer.from('key-010')),
      bee.get(Buffer.from('key-050')),
      bee.get(Buffer.from([0])),
      bee.get(Buffer.from([0, 255])),
      bee.get(Buffer.from([255])),
      collect(bee.createReadStream({ gte: Buffer.from('key-090'), limit: 3 })),
      collect(bee.createReadStream({ gt: Buffer.from('key-020'), lt: Buffer.from('key-024') })),
      collect(bee.createReadStream({ lte: Buffer.from('key-005'), reverse: true, limit: 3 })),
      bee.checkout(bee.version - 2).get(Buffer.from('key-010')),
      bee.checkout(bee.version - 2).get(Buffer.from('key-050'))
    ])).then(([first, deleted, replaced, empty, binary, high, range, exclusive, reverse, oldDeleted, oldReplaced]) => {
      process.stdout.write(JSON.stringify({
        first: first?.value.toString(),
        deleted,
        replaced: replaced?.value.toString(),
        empty: empty?.value.toString('hex'),
        binary: binary?.value.toString('hex'),
        high: high?.value.toString('hex'),
        range: range.map(entry => entry.key.toString()),
        exclusive: exclusive.map(entry => entry.key.toString()),
        reverse: reverse.map(entry => entry.key.toString()),
        oldDeleted: oldDeleted?.value.toString(),
        oldReplaced: oldReplaced?.value.toString()
      }) + '\n')
      socket.end()
    }).catch(fail)
  }
})

await new Promise((resolve, reject) => {
  server.once('error', reject)
  server.listen(0, '127.0.0.1', resolve)
})
process.stdout.write(`${server.address().port} ${core.key.toString('hex')}\n`)

async function collect (stream) {
  const entries = []
  for await (const entry of stream) entries.push(entry)
  return entries
}

async function waitForVersion () {
  while (core.length <= 1) {
    await core.update()
    await new Promise(resolve => setTimeout(resolve, 10))
  }
}

function fail (error) {
  process.stderr.write(`${error.stack || error}\n`)
  process.exitCode = 1
}

process.on('exit', () => {
  fs.rmSync(directory, { recursive: true, force: true })
})
