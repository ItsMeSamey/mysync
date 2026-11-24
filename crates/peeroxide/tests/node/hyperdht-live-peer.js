'use strict'

const DHT = require('hyperdht')
const b4a = require('b4a')
const readline = require('readline')

async function main () {
  const kp = DHT.keyPair()
  const node = new DHT({ ephemeral: false, host: '0.0.0.0', port: 0 })
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })

  let pending = Promise.resolve()
  let announcedTopic = null
  let closing = false
  const send = (message) => process.stdout.write(JSON.stringify(message) + '\n')

  async function shutdown (id) {
    if (closing) return
    closing = true
    rl.close()
    process.stdin.pause()

    let unannounceOk = true
    try {
      // A Rust timeout can leave an announce in flight. Wait for its final
      // writes before withdrawing the topic.
      await pending
      if (announcedTopic) await node.unannounce(announcedTopic, kp)
    } catch {
      unannounceOk = false
    }

    let destroyOk = true
    try {
      await node.destroy()
    } catch {
      destroyOk = false
    }

    const ok = unannounceOk && destroyOk
    if (!ok) process.exitCode = 1
    if (id !== undefined) send({ id, ok, unannounceOk, destroyOk })
  }

  rl.on('line', (line) => {
    if (closing) return
    let req
    try { req = JSON.parse(line) } catch { return }

    const { cmd, id } = req
    if (cmd === 'shutdown') {
      void shutdown(id)
      return
    }

    pending = pending.then(async () => {
      try {
        const topic = b4a.from(req.topic, 'hex')
        if (cmd === 'announce') {
          announcedTopic = topic
          await node.announce(topic, kp, []).finished()
          send({ id, ok: true })
        } else if (cmd === 'lookup') {
          const peers = []
          for await (const data of node.lookup(topic)) {
            for (const peer of data.peers) {
              if (peer.relayAddresses.length === 0) {
                peers.push(b4a.toString(peer.publicKey, 'hex'))
              }
            }
          }
          send({ id, ok: true, peers })
        }
      } catch {
        send({ id, ok: false })
      }
    })
  })

  rl.on('close', () => { void shutdown() })

  // Accept shutdown even if bootstrap is still pending or fails.
  try {
    await node.fullyBootstrapped()
    if (!closing) send({ ready: true, publicKey: b4a.toString(kp.publicKey, 'hex') })
  } catch {
    if (!closing) send({ ready: false })
  }
}

main().catch(() => {
  process.exitCode = 1
  process.stdin.pause()
})
