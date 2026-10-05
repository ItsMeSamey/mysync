'use strict'

const fs = require('fs')
const net = require('net')
const os = require('os')
const path = require('path')
const Hypercore = require('hypercore')
const c = require('compact-encoding')

async function main () {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'hypercore-rust-wire-'))
  const readerMode = process.argv[2] === 'reader' || process.argv[2] === 'reader-encrypted'
  const reorgMode = process.argv[2] === 'writer-reorg'
  const sparseMode = process.argv[2] === 'writer-sparse'
  const encryptedMode = process.argv[2] === 'writer-encrypted' || process.argv[2] === 'reader-encrypted'
  const key = readerMode ? Buffer.from(process.argv[3], 'hex') : null
  const core = new Hypercore(directory, key, {
    encryptionKey: encryptedMode ? Buffer.alloc(32, 0x42) : null
  })
  await core.ready()
  const extension = core.registerExtension('compat-x', {
    encoding: c.raw,
    onmessage (message) {
      if (message.toString() === 'rust-ping') {
        extension.broadcast(Buffer.from('js-reply-one'))
        extension.broadcast(Buffer.from('js-reply-two'))
      }
    }
  })
  if (!readerMode) {
    await core.append([Buffer.from('alpha'), Buffer.from('beta'), Buffer.from('gamma')])
    if (sparseMode) await core.clear(2)
  }

  const server = net.createServer(socket => {
    // Sparse mode deliberately flips the logical Noise/Protomux roles so the
    // Rust side is also exercised as a protocol responder.
    const replication = core.replicate(sparseMode, { live: true })
    socket.pipe(replication).pipe(socket)
    replication.on('error', error => {
      process.stderr.write(`${error.stack || error}\n`)
      socket.destroy()
    })
    if (readerMode) {
      Promise.all([core.get(0), core.get(1), core.get(2)]).then(blocks => {
        process.stdout.write(`received ${blocks.map(block => block.toString()).join(',')}\n`)
        socket.end()
      }).catch(error => {
        process.stderr.write(`${error.stack || error}\n`)
        socket.destroy(error)
      })
    }
    if (reorgMode) {
      setTimeout(async () => {
        await core.truncate(1)
        await core.append([Buffer.from('fork-beta'), Buffer.from('fork-gamma')])
      }, 1000)
    }
    socket.on('close', async () => {
      server.close()
      await core.close()
      fs.rmSync(directory, { recursive: true, force: true })
    })
  })

  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  process.stdout.write(`${server.address().port} ${core.key.toString('hex')}\n`)
}

main().catch(error => {
  process.stderr.write(`${error.stack || error}\n`)
  process.exitCode = 1
})
