const fs = require('fs')
const os = require('os')
const path = require('path')
const surface = require('./surface-lib.cjs')
const Hypercore = require('hypercore')
const Hyperbee = require('hyperbee')

;(async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hb-surface-'))
  const core = new Hypercore(dir)
  await core.ready()
  const bee = new Hyperbee(core)
  await bee.ready()
  const batch = bee.batch()
  await batch.ready()
  const sub = bee.sub('surface')
  await sub.ready()
  process.stdout.write(JSON.stringify({
    hyperbee: surface(bee),
    hyperbeeStatic: surface.statics(Hyperbee),
    batch: surface(batch),
    sub: surface(sub)
  }) + '\n')
  await batch.close()
  await bee.close()
  fs.rmSync(dir, { recursive: true, force: true })
})().catch(err => { console.error(err); process.exitCode = 1 })
