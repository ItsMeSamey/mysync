const Hypercore = require('hypercore')
const fs = require('fs')
const os = require('os')
const path = require('path')

let state = (Number(process.argv[2] || 1) >>> 0) || 1
const steps = Number(process.argv[3] || 40)
function next () {
  state ^= (state << 13) >>> 0
  state ^= state >>> 17
  state ^= (state << 5) >>> 0
  return state >>> 0
}
function hex (b) { return Buffer.from(b).toString('hex') }
function fmtSeek (v) { return v === null ? '-' : `${v[0]}:${v[1]}` }
function data () {
  const n = next() % 7
  const b = Buffer.alloc(n)
  for (let i = 0; i < n; i++) b[i] = next() & 0xff
  return b
}
async function checkpoint (core, step) {
  const av = []
  const values = []
  let full = true
  for (let i = 0; i < core.length; i++) {
    const has = await core.has(i)
    av.push(has ? '1' : '0')
    if (!has) {
      full = false
      values.push('-')
    } else {
      values.push(hex(await core.get(i, { wait: false })))
    }
  }
  const probes = [...new Set([0, Math.floor(core.byteLength / 3), Math.floor(core.byteLength / 2), core.byteLength])]
  const seeks = []
  for (const p of probes) seeks.push(`${p}@${fmtSeek(await core.seek(p, { wait: false }))}`)
  const hash = full ? hex(await core.treeHash()) : '-'
  console.log(`S=${step}|L=${core.length}|B=${core.byteLength}|F=${core.fork}|C=${core.contiguousLength}|A=${av.join('')}|V=${values.join(',')}|Q=${seeks.join(',')}|H=${hash}`)
}

;(async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hc-js-sm-'))
  let core = new Hypercore(dir)
  await core.ready()
  await checkpoint(core, 0)

  for (let i = 1; i <= steps; i++) {
    const op = next() % 4
    try {
      if (op <= 1 || core.length === 0) {
        const block = data()
        await core.append(block)
        console.log(`O=${i}|A=${hex(block)}`)
      } else if (op === 2) {
        const start = next() % core.length
        const end = start + 1 + (next() % (core.length - start))
        const diff = await core.clear(start, end, { diff: true })
        console.log(`O=${i}|C=${start}:${end}:${diff.blocks}`)
      } else {
        const length = next() % (core.length + 1)
        await core.truncate(length)
        console.log(`O=${i}|T=${length}`)
      }
    } catch (err) {
      console.log(`E=${i}|${err && err.code ? err.code : err && err.name ? err.name : 'ERROR'}`)
      break
    }

    if (i % 7 === 0) {
      await core.close()
      core = new Hypercore(dir)
      await core.ready()
      console.log(`O=${i}|R=1`)
    }
    await checkpoint(core, i)
  }

  await core.close()
  fs.rmSync(dir, { recursive: true, force: true })
})().catch(err => {
  console.error(err && err.stack ? err.stack : err)
  process.exitCode = 1
})
