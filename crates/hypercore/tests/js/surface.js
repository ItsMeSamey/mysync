const fs = require('fs')
const os = require('os')
const path = require('path')
const surface = require('./surface-lib')
const Hypercore = require('hypercore')
const Corestore = require('corestore')

;(async () => {
  const coreDir = fs.mkdtempSync(path.join(os.tmpdir(), 'hc-surface-'))
  const storeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'cs-surface-'))
  const core = new Hypercore(coreDir)
  await core.ready()
  const store = new Corestore(storeDir)
  await store.ready()
  process.stdout.write(JSON.stringify({
    hypercore: surface(core),
    hypercoreStatic: surface.statics(Hypercore),
    corestore: surface(store),
    corestoreStatic: surface.statics(Corestore)
  }) + '\n')
  await core.close()
  await store.close()
  fs.rmSync(coreDir, { recursive: true, force: true })
  fs.rmSync(storeDir, { recursive: true, force: true })
})().catch(err => { console.error(err); process.exitCode = 1 })
