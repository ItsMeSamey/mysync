#!/usr/bin/env node
'use strict'

// Bidirectional offline bridge between this port's seven-file RandomAccess
// storage layout and Hypercore JS 11.35.2 hypercore-storage/Corestore.
//
// The bridge intentionally uses the exact hypercore-storage 3.2.1 + encoding
// implementation vendored with this repository. It is a semantic conversion,
// not a filename shim: heads, auth, sparse blocks, Merkle nodes, bitfields,
// user data, hints, marks, groups, and named sessions are translated.

const fs = require('fs')
const path = require('path')
const cryptoNode = require('crypto')

const vendor = path.join(__dirname, 'corestore-bridge-vendor')
const CorestoreStorage = require(path.join(vendor, 'node_modules', 'hypercore-storage'))
const c = require(path.join(vendor, 'node_modules', 'compact-encoding'))
const flat = require(path.join(vendor, 'node_modules', 'flat-tree'))
const hypercoreCrypto = require(path.join(vendor, 'node_modules', 'hypercore-crypto'))
const messages = require(path.join(vendor, 'lib', 'messages'))

const HEADER_SLOT = 4096
const OPLOG_PREFIX = HEADER_SLOT * 2
const TREE_NODE_SIZE = 40
const BITFIELD_PAGE_BYTES = 4096
const BITFIELD_PAGE_BITS = BITFIELD_PAGE_BYTES * 8
const ZERO32 = Buffer.alloc(32)

function die (message) {
  console.error(`corestore-bridge: ${message}`)
  process.exitCode = 1
}

function ensureDir (dir) {
  fs.mkdirSync(dir, { recursive: true })
}

function readIfExists (file) {
  try { return fs.readFileSync(file) } catch (err) {
    if (err.code === 'ENOENT') return Buffer.alloc(0)
    throw err
  }
}

function removeIfExists (target) {
  fs.rmSync(target, { recursive: true, force: true })
}

function crc32 (buffer) {
  let crc = 0xffffffff
  for (let i = 0; i < buffer.length; i++) {
    crc ^= buffer[i]
    for (let j = 0; j < 8; j++) crc = (crc >>> 1) ^ ((crc & 1) ? 0xedb88320 : 0)
  }
  return (crc ^ 0xffffffff) >>> 0
}

function decodeLeader (slot) {
  if (!slot || slot.length < 8) return null
  const stored = slot.readUInt32LE(0)
  const meta = slot.readUInt32LE(4)
  const length = meta >>> 2
  if (length === 0 || length > slot.length - 8) return null
  const payload = slot.subarray(8, 8 + length)
  const checksumInput = Buffer.allocUnsafe(4 + payload.length)
  checksumInput.writeUInt32LE(meta, 0)
  payload.copy(checksumInput, 4)
  if (crc32(checksumInput) !== stored) return null
  return {
    payload,
    headerBit: (meta & 1) !== 0,
    partialBit: (meta & 2) !== 0,
    byteLength: 8 + length
  }
}

function decodeHeaderPayload (payload) {
  const state = { start: 0, end: payload.length, buffer: payload }
  const header = messages.oplog.header.decode(state)
  if (!header.hints) return { header, state }
  header.hints.remoteContiguousLength = state.start < state.end ? c.uint.decode(state) : 0
  header.hints.recovering = state.start < state.end ? c.uint.decode(state) : 0
  return { header, state }
}

function readRustHeader (dir) {
  const oplog = readIfExists(path.join(dir, 'oplog'))
  if (oplog.length < 8) throw new Error(`No Rust oplog found in ${dir}`)
  const first = decodeLeader(oplog.subarray(0, Math.min(HEADER_SLOT, oplog.length)))
  const second = oplog.length >= HEADER_SLOT + 8
    ? decodeLeader(oplog.subarray(HEADER_SLOT, Math.min(OPLOG_PREFIX, oplog.length)))
    : null
  if (!first && !second) throw new Error(`No valid Rust oplog header in ${dir}`)

  let selected
  if (first && second) selected = first.headerBit === second.headerBit ? first : second
  else selected = first || second

  let decoded = decodeHeaderPayload(selected.payload).header
  if (decoded.external) {
    const external = readIfExists(path.join(dir, 'header'))
    const start = Number(decoded.external.start)
    const end = start + Number(decoded.external.length)
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || end > external.length) {
      throw new Error(`External Rust header range ${start}..${end} is invalid`)
    }
    decoded = decodeHeaderPayload(external.subarray(start, end)).header
  }

  // A clean Hypercore close/flush rotates all oplog entries into the header and
  // truncates the entry tail. Refuse an unflushed live/crash image rather than
  // silently exporting a stale authenticated head.
  if (oplog.length > OPLOG_PREFIX) {
    let nonzero = false
    for (let i = OPLOG_PREFIX; i < oplog.length; i++) {
      if (oplog[i] !== 0) { nonzero = true; break }
    }
    if (nonzero) {
      throw new Error(
        `Rust oplog in ${dir} contains unflushed entries. Close or flush the core before interchange.`
      )
    }
  }
  return decoded
}

function encodeRustHeaderPayload (header) {
  const base = c.encode(messages.oplog.header, {
    external: null,
    key: header.key,
    manifest: header.manifest || null,
    keyPair: header.keyPair || null,
    userData: header.userData || [],
    tree: {
      fork: header.tree.fork || 0,
      length: header.tree.length || 0,
      rootHash: header.tree.rootHash || Buffer.alloc(0),
      signature: header.tree.signature || Buffer.alloc(0)
    },
    hints: {
      reorgs: header.hints?.reorgs || [],
      contiguousLength: header.hints?.contiguousLength || 0
    }
  })
  return Buffer.concat([
    base,
    c.encode(c.uint, header.hints?.remoteContiguousLength || 0),
    c.encode(c.uint, header.hints?.recovering || 0)
  ])
}

function encodeLeader (payload, headerBit = true, partialBit = false) {
  if (payload.length >= (1 << 30)) throw new Error('Rust oplog payload exceeds 30-bit limit')
  const meta = (payload.length << 2) | (headerBit ? 1 : 0) | (partialBit ? 2 : 0)
  const checksumInput = Buffer.allocUnsafe(4 + payload.length)
  checksumInput.writeUInt32LE(meta >>> 0, 0)
  payload.copy(checksumInput, 4)
  const out = Buffer.allocUnsafe(8 + payload.length)
  out.writeUInt32LE(crc32(checksumInput), 0)
  out.writeUInt32LE(meta >>> 0, 4)
  payload.copy(out, 8)
  return out
}

function writeRustHeader (dir, header) {
  ensureDir(dir)
  const payload = encodeRustHeaderPayload(header)
  let slotPayload = payload
  if (payload.length > HEADER_SLOT - 8) {
    fs.writeFileSync(path.join(dir, 'header'), payload)
    slotPayload = c.encode(messages.oplog.header, {
      external: { start: 0, length: payload.length }
    })
  } else {
    fs.writeFileSync(path.join(dir, 'header'), Buffer.alloc(0))
  }
  const oplog = Buffer.alloc(OPLOG_PREFIX)
  encodeLeader(slotPayload, true, false).copy(oplog, 0)
  fs.writeFileSync(path.join(dir, 'oplog'), oplog)
}

function parseTreeFile (dir) {
  const file = path.join(dir, 'tree')
  const buffer = readIfExists(file)
  const nodes = new Map()
  for (let offset = 0, index = 0; offset + TREE_NODE_SIZE <= buffer.length; offset += TREE_NODE_SIZE, index++) {
    const size = Number(buffer.readBigUInt64LE(offset))
    const hash = Buffer.from(buffer.subarray(offset + 8, offset + 40))
    if (size === 0 && hash.equals(ZERO32)) continue
    nodes.set(index, { index, size, hash, blank: hash.equals(ZERO32) })
  }
  return nodes
}

function writeTreeFile (dir, nodes) {
  const file = path.join(dir, 'tree')
  ensureDir(dir)
  fs.writeFileSync(file, Buffer.alloc(0))
  if (!nodes.size) return
  const fd = fs.openSync(file, 'r+')
  try {
    for (const node of nodes.values()) {
      if (!Number.isSafeInteger(node.index) || node.index < 0) throw new Error(`Invalid tree node index ${node.index}`)
      if (!Number.isSafeInteger(node.size) || node.size < 0) throw new Error(`Invalid tree node size ${node.size}`)
      const record = Buffer.alloc(TREE_NODE_SIZE)
      record.writeBigUInt64LE(BigInt(node.size), 0)
      Buffer.from(node.hash || ZERO32).copy(record, 8, 0, 32)
      fs.writeSync(fd, record, 0, record.length, node.index * TREE_NODE_SIZE)
    }
  } finally {
    fs.closeSync(fd)
  }
}

function nodeSize (nodes, index) {
  const node = nodes.get(index)
  if (node) return node.size
  if ((index & 1) === 0) throw new Error(`Missing leaf size for tree node ${index}`)
  const iter = flat.iterator(index)
  const left = iter.leftChild()
  const right = iter.rightChild()
  return nodeSize(nodes, left) + nodeSize(nodes, right)
}

function prefixByteLength (nodes, blockIndex) {
  if (blockIndex === 0) return 0
  const roots = flat.fullRoots(blockIndex * 2)
  let total = 0
  for (const root of roots) total += nodeSize(nodes, root)
  return total
}

function readRustBlocks (dir, header, nodes, minimumIndex = 0) {
  const bitfield = readIfExists(path.join(dir, 'bitfield'))
  const data = readIfExists(path.join(dir, 'data'))
  const blocks = []
  const max = Number(header.tree.length || 0)
  for (let index = minimumIndex; index < max; index++) {
    const byte = bitfield[index >>> 3] || 0
    if ((byte & (1 << (index & 7))) === 0) continue
    let leaf = nodes.get(index * 2)
    if (!leaf || leaf.blank) {
      throw new Error(`Available Rust block ${index} is missing its Merkle leaf node`)
    }
    const start = prefixByteLength(nodes, index)
    const end = start + leaf.size
    if (end > data.length) throw new Error(`Rust block ${index} exceeds data store length`)
    blocks.push({ index, value: Buffer.from(data.subarray(start, end)) })
  }
  return blocks
}

function rustBitfieldPages (dir, minimumIndex = 0) {
  const data = readIfExists(path.join(dir, 'bitfield'))
  const pages = []
  for (let offset = 0, pageIndex = 0; offset < data.length; offset += BITFIELD_PAGE_BYTES, pageIndex++) {
    const page = Buffer.alloc(BITFIELD_PAGE_BYTES)
    data.copy(page, 0, offset, Math.min(offset + BITFIELD_PAGE_BYTES, data.length))
    const pageStart = pageIndex * BITFIELD_PAGE_BITS
    if (minimumIndex > pageStart) {
      const stop = Math.min(minimumIndex - pageStart, BITFIELD_PAGE_BITS)
      for (let i = 0; i < stop; i++) page[i >>> 3] &= ~(1 << (i & 7))
    }
    if (page.some(byte => byte !== 0)) pages.push({ index: pageIndex, page })
  }
  return pages
}

function readRustMarks (dir) {
  const data = readIfExists(path.join(dir, 'mark'))
  const marks = []
  for (let offset = 0, index = 0; offset < data.length; offset += BITFIELD_PAGE_BYTES, index++) {
    const page = Buffer.alloc(BITFIELD_PAGE_BYTES)
    data.copy(page, 0, offset, Math.min(offset + BITFIELD_PAGE_BYTES, data.length))
    if (page.some(byte => byte !== 0)) marks.push({ index, page })
  }
  return marks
}

function readSidecar (dir) {
  try { return JSON.parse(fs.readFileSync(path.join(dir, 'corestore-meta.json'), 'utf8')) } catch (err) {
    if (err.code === 'ENOENT') return {}
    throw err
  }
}

function writeSidecar (dir, metadata) {
  fs.writeFileSync(path.join(dir, 'corestore-meta.json'), JSON.stringify(metadata, null, 2) + '\n')
}

function decodeHexMaybe (hex) {
  if (!hex) return null
  if (!/^[0-9a-fA-F]+$/.test(hex) || (hex.length & 1)) throw new Error(`Invalid hex value: ${hex}`)
  return Buffer.from(hex, 'hex')
}

function userDataMapToArray (header) {
  return (header.userData || []).map(({ key, value }) => ({ key, value }))
}

async function collectStream (stream) {
  const out = []
  for await (const item of stream) out.push(item)
  return out
}

async function storageInfo (storage) {
  const rx = storage.read()
  const authP = rx.getAuth()
  const headP = rx.getHead()
  const hintsP = rx.getHints()
  const groupP = rx.getGroup()
  const dependencyP = rx.getDependency ? rx.getDependency() : Promise.resolve(null)
  rx.tryFlush()
  const [auth, head, hints, group, dependency] = await Promise.all([authP, headP, hintsP, groupP, dependencyP])
  const userData = await collectStream(storage.createUserDataStream())
  const marks = await collectStream(storage.createMarkStream())
  return { auth, head, hints, group, dependency, userData, marks }
}

function corestoreTreeMap (data, inherited = null) {
  const nodes = inherited ? new Map(inherited) : new Map()
  for (const node of data.tree || []) {
    nodes.set(Number(node.index), {
      index: Number(node.index),
      size: Number(node.size),
      hash: Buffer.from(node.hash),
      blank: false
    })
  }
  for (const block of data.blocks || []) {
    const index = Number(block.index) * 2
    if (!nodes.has(index)) {
      nodes.set(index, {
        index,
        size: block.value.length,
        hash: Buffer.from(hypercoreCrypto.data(block.value)),
        blank: false
      })
    }
  }
  return nodes
}

function writeSparseData (dir, data, nodes) {
  const file = path.join(dir, 'data')
  fs.writeFileSync(file, Buffer.alloc(0))
  if (!(data.blocks || []).length) return
  const fd = fs.openSync(file, 'r+')
  try {
    for (const block of data.blocks) {
      const index = Number(block.index)
      const offset = prefixByteLength(nodes, index)
      fs.writeSync(fd, Buffer.from(block.value), 0, block.value.length, offset)
    }
  } finally {
    fs.closeSync(fd)
  }
}

function writePages (file, pages, field) {
  fs.writeFileSync(file, Buffer.alloc(0))
  if (!pages.length) return
  const fd = fs.openSync(file, 'r+')
  try {
    for (const item of pages) {
      const page = Buffer.from(item[field])
      fs.writeSync(fd, page, 0, page.length, Number(item.index) * BITFIELD_PAGE_BYTES)
    }
  } finally {
    fs.closeSync(fd)
  }
}

function bitfieldPagesWithBlocks (data) {
  const pages = new Map()
  for (const item of data.bitfield || []) {
    const page = Buffer.alloc(BITFIELD_PAGE_BYTES)
    Buffer.from(item.page).copy(page, 0, 0, BITFIELD_PAGE_BYTES)
    pages.set(Number(item.index), page)
  }
  // CoreStorage session exports can omit a local bitfield page even though the
  // local data pointer contains appended blocks. Rust's packed backend needs an
  // explicit availability bit for every locally stored block.
  for (const block of data.blocks || []) {
    const index = Number(block.index)
    const pageIndex = Math.floor(index / BITFIELD_PAGE_BITS)
    const bit = index - pageIndex * BITFIELD_PAGE_BITS
    let page = pages.get(pageIndex)
    if (!page) {
      page = Buffer.alloc(BITFIELD_PAGE_BYTES)
      pages.set(pageIndex, page)
    }
    page[bit >>> 3] |= 1 << (bit & 7)
  }
  return [...pages.entries()].sort((a, b) => a[0] - b[0]).map(([index, page]) => ({ index, page }))
}

function namedPath (root, name) {
  return path.join(root, 'sessions', cryptoNode.createHash('sha256').update(Buffer.from(name)).digest('hex'))
}

async function corestoreDataFor (db, discoveryKey) {
  const exported = await db.export(discoveryKey, { batches: true }).catch(async err => {
    // hypercore-storage 3.2.1 has an export({batches:true}) bug when there are
    // no sessions. Fall back to the root-only export in that case.
    if (/sessions|iterable|undefined|null/i.test(String(err))) return db.export(discoveryKey)
    throw err
  })
  return exported
}

async function fromCorestore (corestoreDir, rustOutput, discoveryHex) {
  const db = new CorestoreStorage(corestoreDir, { allowBackup: true, readOnly: true })
  try {
    const discoveries = []
    for await (const entry of db.createDiscoveryKeyStream()) discoveries.push(Buffer.from(entry.discoveryKey || entry))
    if (!discoveries.length) throw new Error('Corestore contains no Hypercores')
    const selected = discoveryHex
      ? discoveries.filter(key => key.equals(decodeHexMaybe(discoveryHex)))
      : discoveries
    if (!selected.length) throw new Error(`Discovery key ${discoveryHex} not found in Corestore`)

    const multi = !discoveryHex && selected.length > 1
    ensureDir(rustOutput)
    const written = []
    for (const discoveryKey of selected) {
      const rootDir = multi ? path.join(rustOutput, discoveryKey.toString('hex')) : rustOutput
      removeIfExists(rootDir)
      ensureDir(rootDir)

      const rootStorage = await db.resumeCore(discoveryKey)
      if (!rootStorage) throw new Error(`Could not resume Corestore core ${discoveryKey.toString('hex')}`)
      const exported = await corestoreDataFor(db, discoveryKey)
      const rootInfo = await storageInfo(rootStorage)
      const rootData = exported.data[0]
      const rootNodes = corestoreTreeMap(rootData)
      const auth = rootInfo.auth || exported.auth
      const head = rootInfo.head || exported.head || { fork: 0, length: 0, rootHash: Buffer.alloc(0), signature: Buffer.alloc(0), timestamp: Date.now() }
      const hints = rootInfo.hints || { contiguousLength: 0, remoteContiguousLength: 0, recovering: 0 }

      writeRustHeader(rootDir, {
        key: Buffer.from(auth.key),
        manifest: auth.manifest || null,
        keyPair: auth.keyPair || null,
        userData: rootInfo.userData,
        tree: {
          fork: head.fork || 0,
          length: head.length || 0,
          rootHash: Buffer.from(head.rootHash || Buffer.alloc(0)),
          signature: Buffer.from(head.signature || Buffer.alloc(0))
        },
        hints: {
          reorgs: [],
          contiguousLength: hints.contiguousLength || 0,
          remoteContiguousLength: hints.remoteContiguousLength || 0,
          recovering: hints.recovering || 0
        }
      })
      writeTreeFile(rootDir, rootNodes)
      writeSparseData(rootDir, rootData, rootNodes)
      writePages(path.join(rootDir, 'bitfield'), bitfieldPagesWithBlocks(rootData), 'page')
      writePages(path.join(rootDir, 'mark'), rootInfo.marks || [], 'page')
      if (rootInfo.group?.key) fs.writeFileSync(path.join(rootDir, 'group'), Buffer.from(rootInfo.group.key))
      else fs.writeFileSync(path.join(rootDir, 'group'), Buffer.alloc(0))
      writeSidecar(rootDir, {
        version: 1,
        discoveryKey: discoveryKey.toString('hex'),
        timestamp: head.timestamp || null,
        encryptionKey: auth.encryptionKey ? Buffer.from(auth.encryptionKey).toString('hex') : null,
        groupPointer: rootInfo.group?.pointer ?? null
      })

      const sessionNames = exported.sessions || []
      for (let i = 0; i < sessionNames.length; i++) {
        const name = sessionNames[i]
        const sessionStorage = await rootStorage.resumeSession(name)
        if (!sessionStorage) continue
        const info = await storageInfo(sessionStorage)
        const localData = exported.data[i + 1] || { blocks: [], tree: [], bitfield: [] }
        const sessionNodes = corestoreTreeMap(localData, rootNodes)
        const sessionDir = namedPath(rootDir, name)
        ensureDir(sessionDir)
        const sessionHead = info.head || head
        writeRustHeader(sessionDir, {
          key: Buffer.from(auth.key),
          manifest: auth.manifest || null,
          keyPair: null,
          userData: info.userData,
          tree: {
            fork: sessionHead?.fork || 0,
            length: sessionHead?.length || 0,
            rootHash: Buffer.from(sessionHead?.rootHash || Buffer.alloc(0)),
            signature: Buffer.from(sessionHead?.signature || Buffer.alloc(0))
          },
          hints: {
            reorgs: [],
            contiguousLength: hints.contiguousLength || 0,
            remoteContiguousLength: hints.remoteContiguousLength || 0,
            recovering: hints.recovering || 0
          }
        })
        writeTreeFile(sessionDir, sessionNodes)
        writeSparseData(sessionDir, localData, sessionNodes)
        writePages(path.join(sessionDir, 'bitfield'), bitfieldPagesWithBlocks(localData), 'page')
        writePages(path.join(sessionDir, 'mark'), info.marks || [], 'page')
        if (rootInfo.group?.key) fs.writeFileSync(path.join(sessionDir, 'group'), Buffer.from(rootInfo.group.key))
        else fs.writeFileSync(path.join(sessionDir, 'group'), Buffer.alloc(0))
        const base = Number(info.dependency?.length || 0)
        fs.writeFileSync(path.join(sessionDir, 'session-base'), u64le(base))
        fs.writeFileSync(path.join(sessionDir, 'session-fork'), u64le(head.fork || 0))
        fs.writeFileSync(path.join(sessionDir, 'session-name'), Buffer.from(name))
      }
      await rootStorage.close()
      written.push({ discoveryKey: discoveryKey.toString('hex'), path: rootDir })
    }
    console.log(JSON.stringify({ direction: 'corestore-to-rust', cores: written }, null, 2))
  } finally {
    await db.close().catch(() => {})
  }
}

function u64le (value) {
  const out = Buffer.alloc(8)
  out.writeBigUInt64LE(BigInt(value), 0)
  return out
}

function readU64Sidecar (file, fallback = 0) {
  const data = readIfExists(file)
  return data.length >= 8 ? Number(data.readBigUInt64LE(0)) : fallback
}

function listRustSessions (root) {
  const dir = path.join(root, 'sessions')
  let entries
  try { entries = fs.readdirSync(dir, { withFileTypes: true }) } catch (err) {
    if (err.code === 'ENOENT') return []
    throw err
  }
  const sessions = []
  for (const entry of entries) {
    if (!entry.isDirectory()) continue
    const sessionDir = path.join(dir, entry.name)
    const nameBytes = readIfExists(path.join(sessionDir, 'session-name'))
    if (!nameBytes.length) continue
    sessions.push({ name: nameBytes.toString(), dir: sessionDir })
  }
  return sessions
}

function rustState (dir, minimumIndex = 0) {
  const header = readRustHeader(dir)
  const nodes = parseTreeFile(dir)
  const blocks = readRustBlocks(dir, header, nodes, minimumIndex)
  const bitfield = rustBitfieldPages(dir, minimumIndex)
  const marks = readRustMarks(dir)
  return { header, nodes, blocks, bitfield, marks }
}

function corestoreNodeArray (nodes) {
  const out = []
  for (const node of nodes.values()) {
    if (node.blank) continue
    out.push({ index: node.index, size: node.size, hash: Buffer.from(node.hash) })
  }
  out.sort((a, b) => a.index - b.index)
  return out
}

async function writeCorestoreState (storage, state, head, hints, group) {
  const tx = storage.write()
  tx.setHead(head)
  tx.setHints(hints)
  if (group) {
    tx.setGroup(group)
    // Hypercore's default SessionState keeps a timestamped group index entry
    // alongside the per-core group record. Without it the reopened core still
    // knows its group, but Corestore group discovery silently omits the core.
    tx.putGroupUpdate(group.pointer, head.timestamp, Buffer.from(state.header.key))
  }
  for (const node of corestoreNodeArray(state.nodes)) tx.putTreeNode(node)
  for (const block of state.blocks) tx.putBlock(block.index, block.value)
  for (const page of state.bitfield) tx.putBitfieldPage(page.index, page.page)
  for (const mark of state.marks) tx.putMark(mark.index, mark.page)
  await tx.flush()
}

function rustRoots (rustDir) {
  if (readIfExists(path.join(rustDir, 'oplog')).length) return [rustDir]

  let entries
  try { entries = fs.readdirSync(rustDir, { withFileTypes: true }) } catch (err) {
    if (err.code === 'ENOENT') throw new Error(`Rust storage directory does not exist: ${rustDir}`)
    throw err
  }
  const roots = entries
    .filter(entry => entry.isDirectory())
    .map(entry => path.join(rustDir, entry.name))
    .filter(dir => readIfExists(path.join(dir, 'oplog')).length)
  if (!roots.length) throw new Error(`No Rust Hypercore storage found in ${rustDir}`)
  return roots
}

async function importRustCore (db, rustDir, encryptionHex) {
  const root = rustState(rustDir, 0)
  const sidecar = readSidecar(rustDir)
  const key = Buffer.from(root.header.key)
  const discoveryKey = hypercoreCrypto.discoveryKey(key)
  const expected = sidecar.discoveryKey ? Buffer.from(sidecar.discoveryKey, 'hex') : discoveryKey
  if (!expected.equals(discoveryKey)) throw new Error(`Rust sidecar discovery key does not match header key in ${rustDir}`)
  const encryptionKey = decodeHexMaybe(encryptionHex || sidecar.encryptionKey)

  const storage = await db.createCore({
    key,
    discoveryKey,
    manifest: root.header.manifest || null,
    keyPair: root.header.keyPair || null,
    encryptionKey,
    userData: userDataMapToArray(root.header)
  })
  try {
    const groupBytes = readIfExists(path.join(rustDir, 'group'))
    const group = groupBytes.length === 32 ? await db.createGroup(groupBytes) : null
    const head = {
      fork: root.header.tree.fork || 0,
      length: root.header.tree.length || 0,
      rootHash: Buffer.from(root.header.tree.rootHash || Buffer.alloc(0)),
      signature: Buffer.from(root.header.tree.signature || Buffer.alloc(0)),
      timestamp: sidecar.timestamp || Date.now()
    }
    const hints = {
      contiguousLength: root.header.hints?.contiguousLength || 0,
      remoteContiguousLength: root.header.hints?.remoteContiguousLength || 0,
      recovering: root.header.hints?.recovering || 0
    }
    await writeCorestoreState(storage, root, head, hints, group)

    for (const session of listRustSessions(rustDir)) {
      const base = readU64Sidecar(path.join(session.dir, 'session-base'), 0)
      const state = rustState(session.dir, base)
      const dependencyHead = {
        fork: readU64Sidecar(path.join(session.dir, 'session-fork'), root.header.tree.fork || 0),
        length: base,
        rootHash: Buffer.from(root.header.tree.rootHash || Buffer.alloc(0)),
        signature: Buffer.from(root.header.tree.signature || Buffer.alloc(0)),
        timestamp: head.timestamp
      }
      const sessionStorage = await storage.createSession(session.name, dependencyHead)
      try {
        const sessionHead = {
          fork: state.header.tree.fork || 0,
          length: state.header.tree.length || 0,
          rootHash: Buffer.from(state.header.tree.rootHash || Buffer.alloc(0)),
          signature: Buffer.from(state.header.tree.signature || Buffer.alloc(0)),
          timestamp: head.timestamp
        }
        const tx = sessionStorage.write()
        tx.setHead(sessionHead)
        tx.setHints(hints)
        if (group) tx.setGroup(group)
        for (const { key, value } of state.header.userData || []) tx.putUserData(key, value)
        for (const node of corestoreNodeArray(state.nodes)) tx.putTreeNode(node)
        for (const block of state.blocks) tx.putBlock(block.index, block.value)
        for (const page of state.bitfield) tx.putBitfieldPage(page.index, page.page)
        for (const mark of state.marks) tx.putMark(mark.index, mark.page)
        await tx.flush()
      } finally {
        await sessionStorage.close()
      }
    }

    return {
      discoveryKey: discoveryKey.toString('hex'),
      source: rustDir
    }
  } finally {
    await storage.close()
  }
}

async function toCorestore (rustDir, corestoreDir, encryptionHex) {
  const roots = rustRoots(rustDir)
  removeIfExists(corestoreDir)
  ensureDir(corestoreDir)
  const db = new CorestoreStorage(corestoreDir, { allowBackup: true })
  const written = []
  try {
    for (const root of roots) written.push(await importRustCore(db, root, encryptionHex))
    console.log(JSON.stringify({
      direction: 'rust-to-corestore',
      cores: written,
      path: corestoreDir
    }, null, 2))
  } finally {
    await db.close().catch(() => {})
  }
}

function usage () {
  console.error(`Usage:\n  corestore-bridge.js from-corestore <corestore-dir> <rust-dir> [discovery-key-hex]\n  corestore-bridge.js to-corestore <rust-dir> <corestore-dir> [encryption-key-hex]\n\nThe source core/store must be closed or otherwise quiescent during conversion.`)
}

async function main () {
  const [command, a, b, cArg] = process.argv.slice(2)
  if (!command || !a || !b) {
    usage()
    process.exitCode = 2
    return
  }
  if (command === 'from-corestore') return fromCorestore(path.resolve(a), path.resolve(b), cArg)
  if (command === 'to-corestore') return toCorestore(path.resolve(a), path.resolve(b), cArg)
  usage()
  process.exitCode = 2
}

main().catch(err => die(err.stack || err.message || String(err)))
