const fs = require('fs')
const os = require('os')
const path = require('path')
const surface = require('./surface-lib')
const Corestore = require('corestore')
const Hyperdrive = require('hyperdrive')

;(async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hd-surface-'))
  const dstDir = fs.mkdtempSync(path.join(os.tmpdir(), 'hd-surface-dst-'))
  const store = new Corestore(dir)
  const dstStore = new Corestore(dstDir)
  const drive = new Hyperdrive(store)
  const dst = new Hyperdrive(dstStore)
  await drive.ready()
  await dst.ready()
  await drive.put('/surface', Buffer.from('surface'))
  const batch = drive.batch()
  await batch.ready()
  const monitor = drive.monitor('/surface')
  await monitor.ready()
  const mirror = drive.mirror(dst, { dryRun: true })
  process.stdout.write(JSON.stringify({
    hyperdrive: surface(drive),
    hyperdriveStatic: surface.statics(Hyperdrive),
    batch: surface(batch),
    monitor: surface(monitor),
    mirror: surface(mirror)
  }) + '\n')
  await monitor.close()
  await batch.close()
  await drive.close()
  await dst.close()
  fs.rmSync(dir, { recursive: true, force: true })
  fs.rmSync(dstDir, { recursive: true, force: true })
})().catch(err => { console.error(err); process.exitCode = 1 })
