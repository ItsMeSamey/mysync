const path = require('path')

const reference = process.env.HYPERDRIVE_JS_DIR
if (!reference) throw new Error('HYPERDRIVE_JS_DIR is required')
const Hyperdrive = require(path.join(reference, 'index.js'))
const Corestore = require(path.join(reference, 'node_modules', 'corestore'))

async function main () {
  const mode = process.argv[2]
  const directory = process.argv[3]
  const key = process.argv[4] ? Buffer.from(process.argv[4], 'hex') : null
  const store = new Corestore(directory)
  const drive = new Hyperdrive(store, key)
  await drive.ready()

  if (mode === 'create') {
    await drive.put('/from-js.txt', Buffer.from('written by JavaScript'), {
      executable: true,
      metadata: { runtime: 'js' }
    })
    await drive.symlink('/js-link', '/from-js.txt')
    process.stdout.write(JSON.stringify({
      key: drive.key.toString('hex'),
      contentKey: drive.contentKey.toString('hex')
    }) + '\n')
  } else if (mode === 'verify') {
    const data = await drive.get('/from-rust.txt')
    const entry = await drive.entry('/from-rust.txt')
    process.stdout.write(JSON.stringify({
      data: data.toString(),
      metadata: entry.value.metadata,
      contentKey: drive.contentKey.toString('hex')
    }) + '\n')
  } else {
    throw new Error(`unknown mode: ${mode}`)
  }

  await drive.close()
}

main().catch(err => {
  console.error(err)
  process.exitCode = 1
})
