const path = require('path')
const { Writable } = require('streamx')

const reference = process.env.HYPERDRIVE_JS_DIR
const Hyperdrive = reference ? require(path.join(reference, 'index.js')) : require('hyperdrive')
const Corestore = reference ? require(path.join(reference, 'node_modules', 'corestore')) : require('corestore')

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
  } else if (mode === 'features') {
    await drive.put('/a', Buffer.from('a'))
    await drive.put('/b', Buffer.from('old-b'))
    const previous = drive.version
    const blobsAtPrevious = await drive.getBlobsLength(previous)
    const checkout = drive.checkout(previous)

    await drive.del('/a')
    await drive.put('/b', Buffer.from('new-b'))
    await drive.put('/c', Buffer.from('c'))

    const entries = []
    for await (const entry of drive.entries({ gte: '/b', lt: '/d' })) entries.push(entry.key)
    const diff = []
    for await (const change of drive.diff(previous, '/')) {
      diff.push([
        change.left ? change.left.key : null,
        change.right ? change.right.key : null
      ])
    }

    const batch = drive.batch()
    await batch.put('/batch', Buffer.from('batch'))
    await batch.symlink('/batch-link', '/batch')
    const batchBefore = await drive.get('/batch')
    const batchPending = await batch.get('/batch')
    await batch.flush()

    const ws = drive.createWriteStream('/stream', {
      executable: true,
      metadata: { streamed: true }
    })
    ws.write(Buffer.alloc(65535, 'a'))
    await Writable.drained(ws)
    ws.write(Buffer.from('b'))
    await Writable.drained(ws)
    const streamClosed = new Promise((resolve, reject) => {
      ws.once('finish', resolve)
      ws.once('error', reject)
    })
    ws.end()
    await streamClosed

    const streamed = []
    for await (const chunk of drive.createReadStream('/stream', {
      start: 65534,
      length: 2
    })) streamed.push(chunk)
    const streamEntry = await drive.entry('/stream')

    await drive.put('/dedup', Buffer.from('old'))
    const dedupBlobs = await drive.getBlobs()
    const dedupBefore = dedupBlobs.core.length
    const dedupWs = drive.createWriteStream('/dedup', { dedup: true })
    dedupWs.write(Buffer.from('old'))
    await Writable.drained(dedupWs)
    dedupWs.write(Buffer.from('new'))
    await Writable.drained(dedupWs)
    const dedupClosed = new Promise((resolve, reject) => {
      dedupWs.once('finish', resolve)
      dedupWs.once('error', reject)
    })
    dedupWs.end()
    await dedupClosed
    const dedupEntry = await drive.entry('/dedup')
    const dedupContent = await drive.get('/dedup')
    const dedupResult = {
      blockMap: dedupEntry.value.blob.blockMap === true,
      blockLength: dedupEntry.value.blob.blockLength,
      content: dedupContent.toString(),
      growth: dedupBlobs.core.length - dedupBefore
    }

    await drive.put('/wait-local', Buffer.from('wait-local'))
    await drive.clear('/wait-local')
    let nowaitError = null
    try {
      await drive.get('/wait-local', { wait: false })
    } catch (err) {
      nowaitError = err.code || err.message
    }

    await drive.put('/ignored/a', Buffer.from('ignored-a'))
    await drive.put('/visible', Buffer.from('visible'))
    const ignoredList = []
    for await (const entry of drive.list('/', { ignore: 'ignored' })) ignoredList.push(entry.key)

    const batchAfter = await drive.get('/batch')
    const hasBeforeClear = await drive.has('/batch')
    await drive.clear('/batch')
    const hasAfterClear = await drive.has('/batch')
    const monitor = drive.monitor('/stream')
    await monitor.ready()
    const monitorInitial = {
      peers: monitor.peers,
      upload: {
        blocks: monitor.uploadStats.blocks,
        monitoringBytes: monitor.uploadStats.monitoringBytes,
        targetBytes: monitor.uploadStats.targetBytes,
        targetBlocks: monitor.uploadStats.targetBlocks
      },
      download: {
        blocks: monitor.downloadStats.blocks,
        monitoringBytes: monitor.downloadStats.monitoringBytes,
        targetBytes: monitor.downloadStats.targetBytes,
        targetBlocks: monitor.downloadStats.targetBlocks
      }
    }
    await monitor.close()
    const historicalB = await checkout.get('/b')
    const historicalC = await checkout.get('/c')
    await checkout.close()

    await drive.truncate(previous)
    const afterTruncate = {
      version: drive.version,
      blobs: (await drive.getBlobs()).core.length,
      a: (await drive.get('/a')).toString(),
      b: (await drive.get('/b')).toString(),
      c: await drive.get('/c')
    }

    const mirrorSrcStore = new Corestore(directory + '-mirror-src')
    const mirrorDstStore = new Corestore(directory + '-mirror-dst')
    const mirrorSrc = new Hyperdrive(mirrorSrcStore)
    const mirrorDst = new Hyperdrive(mirrorDstStore)
    await mirrorSrc.ready()
    await mirrorDst.ready()
    await mirrorSrc.put('/same', Buffer.from('same'))
    await mirrorDst.put('/same', Buffer.from('same'))
    await mirrorSrc.put('/change', Buffer.from('new'))
    await mirrorDst.put('/change', Buffer.from('old'))
    await mirrorSrc.put('/meta', Buffer.from('payload'), { executable: true, metadata: { v: 2 } })
    await mirrorDst.put('/meta', Buffer.from('payload'), { metadata: { v: 1 } })
    const oldMeta = await mirrorDst.entry('/meta')
    await mirrorDst.put('/remove', Buffer.from('remove'))
    await mirrorSrc.symlink('/link', '/same')
    const mirrorChanges = []
    const mirror = mirrorSrc.mirror(mirrorDst, { batch: true, includeEquals: true })
    for await (const change of mirror) mirrorChanges.push(change.op)
    const mirroredMeta = await mirrorDst.entry('/meta')
    const mirrorResult = {
      count: mirror.count,
      bytesRemoved: mirror.bytesRemoved,
      bytesAdded: mirror.bytesAdded,
      changes: mirrorChanges.sort(),
      change: (await mirrorDst.get('/change')).toString(),
      removed: await mirrorDst.get('/remove'),
      link: (await mirrorDst.entry('/link')).value.linkname,
      meta: mirroredMeta.value.metadata,
      executable: mirroredMeta.value.executable,
      retainedBlob: JSON.stringify(mirroredMeta.value.blob) === JSON.stringify(oldMeta.value.blob)
    }
    await mirrorSrc.close()
    await mirrorDst.close()

    const mirrorDedupSrcStore = new Corestore(directory + '-mirror-dedup-src')
    const mirrorDedupDstStore = new Corestore(directory + '-mirror-dedup-dst')
    const mirrorDedupSrc = new Hyperdrive(mirrorDedupSrcStore)
    const mirrorDedupDst = new Hyperdrive(mirrorDedupDstStore)
    await mirrorDedupSrc.ready()
    await mirrorDedupDst.ready()
    const mirrorPayload = Buffer.alloc(4 * 1024 * 1024)
    let mirrorState = 0x12345678
    for (let i = 0; i < mirrorPayload.length; i++) {
      mirrorState ^= mirrorState << 13
      mirrorState ^= mirrorState >>> 17
      mirrorState ^= mirrorState << 5
      mirrorState >>>= 0
      mirrorPayload[i] = mirrorState & 0xff
    }
    await mirrorDedupSrc.put('/large', mirrorPayload)
    const mirrorDedupBlobs = await mirrorDedupDst.getBlobs()
    let mirrorDedupBefore = mirrorDedupBlobs.core.length
    const mirrorDedupFirst = mirrorDedupSrc.mirror(mirrorDedupDst, { dedup: true, progress: true })
    await mirrorDedupFirst.done()
    const firstGrowth = mirrorDedupBlobs.core.length - mirrorDedupBefore

    mirrorPayload[2000000] ^= 1
    await mirrorDedupSrc.put('/large', mirrorPayload)
    mirrorDedupBefore = mirrorDedupBlobs.core.length
    const mirrorDedupSecond = mirrorDedupSrc.mirror(mirrorDedupDst, { dedup: true, progress: true })
    await mirrorDedupSecond.done()
    const mirrorDedupEntry = await mirrorDedupDst.entry('/large')
    const mirrorDedupContent = await mirrorDedupDst.get('/large')
    const mirrorDedupResult = {
      firstGrowth,
      secondGrowth: mirrorDedupBlobs.core.length - mirrorDedupBefore,
      blockMap: mirrorDedupEntry.value.blob.blockMap === true,
      contentMatches: mirrorDedupContent.equals(mirrorPayload),
      firstPreloaded: mirrorDedupFirst.preloaded,
      firstProgress: mirrorDedupFirst.downloadProgress,
      secondPreloaded: mirrorDedupSecond.preloaded,
      secondProgress: mirrorDedupSecond.downloadProgress
    }
    await mirrorDedupSrc.close()
    await mirrorDedupDst.close()

    process.stdout.write(JSON.stringify({
      previous,
      blobsAtPrevious,
      entries,
      diff,
      historicalB: historicalB.toString(),
      historicalC,
      batchBefore: batchBefore && batchBefore.toString(),
      batchPending: batchPending.toString(),
      batchAfter: batchAfter && batchAfter.toString(),
      stream: Buffer.concat(streamed).toString(),
      streamBlockLength: streamEntry.value.blob.blockLength,
      dedup: dedupResult,
      nowaitError,
      ignoredList,
      hasBeforeClear,
      hasAfterClear,
      monitorInitial,
      afterTruncate,
      mirror: mirrorResult,
      mirrorDedup: mirrorDedupResult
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
