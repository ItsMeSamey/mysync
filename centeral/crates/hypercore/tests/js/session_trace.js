'use strict'

const fs = require('fs')
const os = require('os')
const path = require('path')
const Hypercore = require('hypercore')

async function main () {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'hypercore-session-trace-'))
  const core = new Hypercore(directory)
  await core.ready()
  await core.append([Buffer.from('a'), Buffer.from('bb'), Buffer.from('ccc')])
  const snapshot = core.snapshot()
  await snapshot.ready()
  const child = snapshot.session()
  await child.ready()
  const strong = core.session()
  const weak = core.session({ weak: true })
  const readonly = core.session({ writable: false, active: false })
  await Promise.all([strong.ready(), weak.ready(), readonly.ready()])

  await core.append(Buffer.from('dddd'))
  process.stdout.write(`GROW=${core.length}:${snapshot.length}:${child.length}:${(await snapshot.get(2)).toString()}\n`)
  await core.truncate(1)
  await core.append(Buffer.from('fork'))
  process.stdout.write(`FORK=${core.fork}:${core.length}:${snapshot.fork}:${snapshot.length}:${(await snapshot.get(2)).toString()}\n`)
  process.stdout.write(`FLAGS=${snapshot.snapshotted}:${snapshot.writable}:${child.snapshotted}:${child.writable}\n`)
  process.stdout.write(`SESSIONS=${strong.writable}:${strong.weak}:${weak.writable}:${weak.weak}:${readonly.writable}:${core.core.activeSessions}\n`)

  await readonly.close()
  await weak.close()
  await strong.close()
  await child.close()
  await snapshot.close()
  await core.close()
  fs.rmSync(directory, { recursive: true, force: true })
}

main().catch(error => {
  process.stderr.write(`${error.stack || error}\n`)
  process.exitCode = 1
})
