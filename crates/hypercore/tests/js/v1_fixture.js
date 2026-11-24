'use strict'

const Hypercore = require('hypercore')
const crypto = require('hypercore-crypto')

async function main () {
  const [directory] = process.argv.slice(2)
  const core = new Hypercore(directory, null, { keyPair: crypto.keyPair(Buffer.alloc(32, 0x71)) })
  await core.ready()
  await core.append([Buffer.from('v1-zero'), Buffer.from('v1-one')])
  process.stdout.write(`${core.key.toString('hex')}\n`)
  await core.close()
}

main().catch(error => {
  process.stderr.write(`${error.stack || error}\n`)
  process.exitCode = 1
})
