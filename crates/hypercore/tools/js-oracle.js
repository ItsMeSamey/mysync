#!/usr/bin/env node
'use strict'

const readline = require('readline')
const path = require('path')
const fs = require('fs')

const root = process.env.HYPERCORE_JS_REF || path.resolve(__dirname, '../tests/js/node_modules/hypercore')
const resolveFromRoot = specifier => require.resolve(specifier, { paths: [root] })
function packageJson(specifier) {
  let directory = path.dirname(resolveFromRoot(specifier))
  while (directory !== path.dirname(directory)) {
    const manifest = path.join(directory, 'package.json')
    if (fs.existsSync(manifest)) return require(manifest)
    directory = path.dirname(directory)
  }
  throw new Error(`Cannot find package.json for ${specifier}`)
}
const Hypercore = require(path.join(root, 'index.js'))
const HypercoreStorage = require(resolveFromRoot('hypercore-storage'))
const hcPkg = require(path.join(root, 'package.json'))
const storagePkg = packageJson('hypercore-storage')
const rocksPkg = packageJson('rocksdb-native')
const protomuxPkg = packageJson('protomux')
const secretPkg = packageJson('@hyperswarm/secret-stream')

const handles = new Map()
let next = 1
function alloc(kind, value) { const id = `${kind}${next++}`; handles.set(id, { kind, value }); return id }
function get(id, kind) { const h = handles.get(id); if (!h || h.kind !== kind) throw new Error(`Unknown ${kind} handle: ${id}`); return h.value }
function fromHex(value) { return value == null ? value : Buffer.from(value, 'hex') }
function encode(value) {
  if (value === undefined) return { type: 'undefined' }
  if (value === null || typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') return value
  if (Buffer.isBuffer(value) || value instanceof Uint8Array) return { hex: Buffer.from(value).toString('hex') }
  if (Array.isArray(value)) return value.map(encode)
  if (typeof value === 'object') {
    const out = {}
    for (const key of Object.keys(value).sort()) {
      if (typeof value[key] !== 'function') out[key] = encode(value[key])
    }
    return out
  }
  return String(value)
}
function errorShape(error) {
  return { name: error?.name || 'Error', code: error?.code ?? null, message: error?.message || String(error) }
}
function coreState(core) {
  return {
    key: core.key,
    discoveryKey: core.discoveryKey,
    length: core.length,
    byteLength: core.byteLength,
    fork: core.fork,
    contiguousLength: core.contiguousLength,
    writable: core.writable,
    opened: core.opened,
    closed: core.closed,
    snapshotted: core.snapshotted,
    sessions: core.core?.sessionStates?.length ?? null
  }
}

async function dispatch(req) {
  switch (req.op) {
    case 'ping': return { hypercore: hcPkg.version, hypercoreStorage: storagePkg.version }
    case 'versions': return { hypercore: hcPkg.version, storage: storagePkg.version, rocksdbNative: rocksPkg.version, protomux: protomuxPkg.version, secretStream: secretPkg.version }
    case 'storage.open': {
      fs.mkdirSync(req.path, { recursive: true })
      const storage = new HypercoreStorage(req.path, req.options || {})
      await storage.ready()
      return { handle: alloc('storage', storage), version: storage.version }
    }
    case 'storage.close': {
      const storage = get(req.handle, 'storage'); await storage.close(); handles.delete(req.handle); return true
    }
    case 'storage.getSeed': return get(req.handle, 'storage').getSeed()
    case 'storage.setSeed': return get(req.handle, 'storage').setSeed(fromHex(req.seed), { overwrite: req.overwrite !== false })
    case 'storage.getDefaultDiscoveryKey': return get(req.handle, 'storage').getDefaultDiscoveryKey()
    case 'storage.setDefaultDiscoveryKey': return get(req.handle, 'storage').setDefaultDiscoveryKey(fromHex(req.discoveryKey), { overwrite: req.overwrite !== false })
    case 'storage.hasCore': return get(req.handle, 'storage').hasCore(fromHex(req.discoveryKey), { ifMigrated: !!req.ifMigrated })
    case 'storage.getAuth': return get(req.handle, 'storage').getAuth(fromHex(req.discoveryKey))
    case 'storage.getInfo': return get(req.handle, 'storage').getInfo(fromHex(req.discoveryKey), req.options || {})
    case 'storage.getAlias': return get(req.handle, 'storage').getAlias({ namespace: fromHex(req.namespace), name: req.name })
    case 'storage.discoveryKeys': {
      const storage = get(req.handle, 'storage')
      const out = []
      for await (const key of storage.createDiscoveryKeyStream(req.namespace ? fromHex(req.namespace) : undefined)) out.push(key)
      return out
    }
    case 'storage.aliases': {
      const storage = get(req.handle, 'storage')
      const out = []
      for await (const alias of storage.createAliasStream(fromHex(req.namespace))) out.push(alias)
      return out
    }
    case 'storage.audit': await get(req.handle, 'storage').audit(); return true
    case 'storage.setRecovering': await get(req.handle, 'storage').setRecovering(); return true
    case 'storage.deleteCore': {
      const storage = get(req.handle, 'storage')
      const core = await storage.resumeCore(fromHex(req.discoveryKey))
      if (!core) return false
      await storage.deleteCore(core.core)
      await core.close()
      return true
    }
    case 'storage.createAtom': return { handle: alloc('atom', get(req.handle, 'storage').createAtom()) }
    case 'atom.flush': await get(req.handle, 'atom').flush(); return true
    case 'storage.createCore': {
      const storage = get(req.handle, 'storage')
      const core = await storage.createCore({
        key: fromHex(req.key), discoveryKey: fromHex(req.discoveryKey), manifest: req.manifest || null,
        keyPair: req.keyPair || null, encryptionKey: fromHex(req.encryptionKey), userData: req.userData || null
      })
      return { handle: alloc('storageCore', core), core: core.core }
    }
    case 'storage.resumeCore': {
      const core = await get(req.handle, 'storage').resumeCore(fromHex(req.discoveryKey))
      return core ? { handle: alloc('storageCore', core), core: core.core } : null
    }
    case 'storage.createSession': {
      const core = await get(req.handle, 'storageCore').createSession(req.name, req.head || null)
      return { handle: alloc('storageCore', core), core: core.core }
    }
    case 'storage.resumeSession': {
      const core = await get(req.handle, 'storageCore').resumeSession(req.name)
      return core ? { handle: alloc('storageCore', core), core: core.core } : null
    }
    case 'storage.createAtomicSession': {
      const core = await get(req.handle, 'storageCore').createAtomicSession(get(req.atom, 'atom'), req.head || null)
      return { handle: alloc('storageCore', core), core: core.core }
    }
    case 'storage.snapshot': {
      const core = get(req.handle, 'storageCore').snapshot()
      return { handle: alloc('storageCore', core), core: core.core }
    }
    case 'storage.deleteSessions': await get(req.handle, 'storageCore').deleteSessions(); return true
    case 'storage.read': {
      const core = get(req.handle, 'storageCore')
      const rx = core.read(req.fork === undefined ? -1 : req.fork)
      const pending = []
      for (const item of req.items || []) {
        const [kind, arg] = item
        let promise
        if (kind === 'auth') promise = rx.getAuth()
        else if (kind === 'head') promise = rx.getHead()
        else if (kind === 'sessions') promise = rx.getSessions()
        else if (kind === 'dependency') promise = rx.getDependency()
        else if (kind === 'hints') promise = rx.getHints()
        else if (kind === 'group') promise = rx.getGroup()
        else if (kind === 'block') promise = rx.getBlock(arg)
        else if (kind === 'tree') promise = rx.getTreeNode(arg)
        else if (kind === 'bitfield') promise = rx.getBitfieldPage(arg)
        else if (kind === 'mark') promise = rx.getMark(arg)
        else if (kind === 'userData') promise = rx.getUserData(arg)
        else throw new Error(`Unsupported storage read: ${kind}`)
        pending.push([`${kind}:${arg ?? ''}`, promise])
      }
      rx.tryFlush()
      const out = {}
      for (const [key, promise] of pending) out[key] = await promise
      return out
    }
    case 'core.open': {
      const storage = req.storage || req.path
      const key = fromHex(req.key)
      const core = new Hypercore(storage, key, req.options || {})
      await core.ready()
      return { handle: alloc('core', core), state: coreState(core) }
    }
    case 'core.session': {
      const core = get(req.handle, 'core').session(req.options || {})
      await core.ready()
      return { handle: alloc('core', core), state: coreState(core) }
    }
    case 'core.snapshot': {
      const core = get(req.handle, 'core').snapshot()
      await core.ready()
      return { handle: alloc('core', core), state: coreState(core) }
    }
    case 'core.append': return get(req.handle, 'core').append((req.blocks || []).map(fromHex))
    case 'core.get': return get(req.handle, 'core').get(req.index, req.options || {})
    case 'core.seek': return get(req.handle, 'core').seek(req.bytes, req.options || {})
    case 'core.update': return get(req.handle, 'core').update(req.options || {})
    case 'core.truncate': return get(req.handle, 'core').truncate(req.length, req.options || {})
    case 'core.clear': return get(req.handle, 'core').clear(req.start, req.end, req.options || {})
    case 'core.commit': return get(req.handle, 'core').commit(get(req.session, 'core'), req.options || {})
    case 'core.setUserData': return get(req.handle, 'core').setUserData(req.key, fromHex(req.value))
    case 'core.getUserData': return get(req.handle, 'core').getUserData(req.key)
    case 'core.state': return coreState(get(req.handle, 'core'))
    case 'core.close': await get(req.handle, 'core').close(); handles.delete(req.handle); return true
    case 'core.purge': await get(req.handle, 'core').purge(); return true
    default: throw new Error(`Unknown oracle operation: ${req.op}`)
  }
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
let chain = Promise.resolve()
rl.on('line', line => {
  if (!line.trim()) return
  chain = chain.then(async () => {
    let id = null
    try {
      const request = JSON.parse(line); id = request.id ?? null
      const result = await dispatch(request)
      process.stdout.write(JSON.stringify({ id, ok: true, result: encode(result) }) + '\n')
    } catch (error) {
      process.stdout.write(JSON.stringify({ id, ok: false, error: errorShape(error) }) + '\n')
    }
  })
})
