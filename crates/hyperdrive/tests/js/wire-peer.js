'use strict'

const fs = require('fs')
const net = require('net')
const os = require('os')
const path = require('path')

const reference = process.env.HYPERDRIVE_JS_DIR
const Hyperdrive = reference ? require(path.join(reference, 'index.js')) : require('hyperdrive')
const Corestore = reference ? require(path.join(reference, 'node_modules', 'corestore')) : require('corestore')

const boundarySizes = [1, 2, 15, 16, 17, 1023, 1024, 65535, 65536, 65537, 131071, 131072, 131073]

function fixture (size) {
  const data = Buffer.alloc(size)
  for (let i = 0; i < size; i++) data[i] = (i * 31 + size) % 251
  return data
}

async function populate (drive) {
  const large = Buffer.alloc(3 * 65536 + 137)
  for (let i = 0; i < large.byteLength; i++) large[i] = i % 251
  await drive.put('/wire.txt', Buffer.from('wire data from JavaScript'), {
    executable: true,
    metadata: { direction: 'js-to-rust' }
  })
  await drive.put('/empty', Buffer.alloc(0))
  await drive.put('/large.bin', large, { metadata: { blocks: 4 } })
  for (const size of boundarySizes) {
    await drive.put(`/sizes/${size}.bin`, fixture(size), { metadata: { size, boundary: true } })
  }
  await drive.put('/nested/deep/file with spaces.txt', Buffer.from('nested JavaScript'))
  await drive.put('/unicode-π-雪.txt', Buffer.from('unicode JavaScript'))
  await drive.put('/overwritten', Buffer.from('old'))
  await drive.put('/overwritten', Buffer.from('new JavaScript'), { metadata: { revision: 2 } })
  await drive.put('/deleted', Buffer.from('gone'))
  await drive.del('/deleted')
  await drive.symlink('/wire-link', '/wire.txt', { metadata: { kind: 'symlink' } })
  await drive.symlink('/relative-link', '../nested/deep/file with spaces.txt')
}

async function main () {
  const mode = process.argv[2]
  const reader = mode === 'reader'
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'hyperdrive-rust-wire-'))
  const key = reader ? Buffer.from(process.argv[3], 'hex') : null
  const expected = reader ? process.argv[4] : null
  const store = new Corestore(directory)
  const drive = new Hyperdrive(store, key)
  await drive.ready()

  if (!reader) await populate(drive)

  const server = net.createServer(socket => {
    const replication = drive.replicate(false, { live: true })
    socket.pipe(replication).pipe(socket)
    replication.on('error', error => {
      process.stderr.write(`${error.stack || error}\n`)
      socket.destroy()
    })

    if (reader) {
      const verify = async () => {
        const deadline = Date.now() + 20000
        while (drive.version <= 1 && Date.now() < deadline) {
          await drive.update({ wait: false })
          if (drive.version <= 1) await new Promise(resolve => setTimeout(resolve, 10))
        }
        if (drive.version <= 1) {
          throw new Error(`timed out waiting for metadata length=${drive.core.length} contiguous=${drive.core.contiguousLength}`)
        }
        const entry = await drive.entry('/wire.txt')
        if (entry === null) throw new Error('replicated metadata is missing /wire.txt')
        const data = await drive.get('/wire.txt')
        const empty = await drive.get('/empty')
        const large = await drive.get('/large.bin')
        const link = await drive.entry('/wire-link')
        if (data.toString() !== expected) throw new Error('unexpected /wire.txt')
        if (empty.byteLength !== 0) throw new Error('empty file was not empty')
        if (large.byteLength !== 3 * 65536 + 137) throw new Error('large file length mismatch')
        for (let i = 0; i < large.byteLength; i++) {
          if (large[i] !== i % 251) throw new Error(`large file mismatch at ${i}`)
        }
        for (const size of boundarySizes) {
          const boundary = await drive.get(`/sizes/${size}.bin`)
          if (!boundary.equals(fixture(size))) throw new Error(`boundary file mismatch at ${size}`)
          const boundaryEntry = await drive.entry(`/sizes/${size}.bin`)
          if (boundaryEntry.value.metadata.size !== size || boundaryEntry.value.metadata.boundary !== true) {
            throw new Error(`boundary metadata mismatch at ${size}`)
          }
        }
        const nested = await drive.get('/nested/deep/file with spaces.txt')
        const unicode = await drive.get('/unicode-π-雪.txt')
        const overwritten = await drive.get('/overwritten')
        const deleted = await drive.entry('/deleted')
        const relative = await drive.entry('/relative-link', { follow: true })
        if (nested.toString() !== 'nested Rust') throw new Error('nested path mismatch')
        if (unicode.toString() !== 'unicode Rust') throw new Error('unicode path mismatch')
        if (overwritten.toString() !== 'new Rust') throw new Error('overwrite mismatch')
        if (deleted !== null) throw new Error('deleted entry replicated')
        if (relative.key !== '/nested/deep/file with spaces.txt') throw new Error('relative symlink mismatch')
        process.stdout.write(`RESULT ${JSON.stringify({
          data: data.toString(),
          metadata: entry.value.metadata,
          executable: entry.value.executable,
          linkname: link.value.linkname,
          contentKey: drive.contentKey.toString('hex'),
          boundaryCases: boundarySizes.length
        })}\n`)
        socket.end()
      }
      verify().catch(error => {
        process.stderr.write(`${error.stack || error}\n`)
        socket.destroy(error)
      })
    }

    socket.on('close', async () => {
      server.close()
      await drive.close()
      fs.rmSync(directory, { recursive: true, force: true })
    })
  })

  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  process.stdout.write(
    `${server.address().port} ${drive.key.toString('hex')} ${drive.contentKey ? drive.contentKey.toString('hex') : '-'}\n`
  )
}

main().catch(error => {
  process.stderr.write(`${error.stack || error}\n`)
  process.exitCode = 1
})
