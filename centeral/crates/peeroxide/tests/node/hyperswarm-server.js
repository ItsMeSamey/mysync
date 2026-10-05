'use strict'

const DHT = require('hyperdht')
const Hyperswarm = require('hyperswarm')
const b4a = require('b4a')
const readline = require('readline')

async function main () {
  const bootstrap = new DHT({
    ephemeral: false,
    firewalled: false,
    host: '127.0.0.1',
    port: 0,
    bootstrap: []
  })
  await bootstrap.fullyBootstrapped()
  const bsPort = bootstrap.address().port
  const bsAddr = [{ host: '127.0.0.1', port: bsPort }]

  const node1 = new DHT({ ephemeral: false, firewalled: false, host: '127.0.0.1', bootstrap: bsAddr })
  const node2 = new DHT({ ephemeral: false, firewalled: false, host: '127.0.0.1', bootstrap: bsAddr })
  await node1.fullyBootstrapped()
  await node2.fullyBootstrapped()

  const serverDht = new DHT({ host: '127.0.0.1', bootstrap: bsAddr })
  await serverDht.fullyBootstrapped()

  const swarm = new Hyperswarm({ dht: serverDht })

  let connResolve = null
  const sockets = new Set()

  swarm.on('connection', (socket, info) => {
    sockets.add(socket)
    const remotePk = b4a.toString(info.publicKey, 'hex')

    socket.on('data', (data) => {
      process.stdout.write(JSON.stringify({
        event: 'data',
        from: remotePk,
        payload: b4a.toString(data, 'hex')
      }) + '\n')
    })

    socket.on('message', (data) => {
      process.stdout.write(JSON.stringify({
        event: 'message',
        from: remotePk,
        payload: b4a.toString(data, 'hex')
      }) + '\n')
    })

    socket.on('error', (err) => {
      process.stderr.write('conn error: ' + err.message + '\n')
    })

    socket.on('close', () => {
      sockets.delete(socket)
      process.stdout.write(JSON.stringify({
        event: 'disconnected',
        from: remotePk
      }) + '\n')
    })

    socket.write(b4a.from('hello from node'))

    process.stdout.write(JSON.stringify({
      event: 'connected',
      remotePk,
      isInitiator: info.client
    }) + '\n')

    if (connResolve) {
      connResolve(socket)
      connResolve = null
    }
  })

  const serverPk = b4a.toString(swarm.keyPair.publicKey, 'hex')

  const serverDhtPort = swarm.dht.address().port

  process.stdout.write(JSON.stringify({
    ready: true,
    port: bsPort,
    publicKey: serverPk,
    node1Port: node1.address().port,
    node2Port: node2.address().port,
    serverDhtPort
  }) + '\n')

  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })

  rl.on('line', async (line) => {
    let req
    try {
      req = JSON.parse(line.trim())
    } catch (e) {
      return
    }

    const { cmd, id } = req

    try {
      if (cmd === 'join') {
        const topic = b4a.from(req.topic, 'hex')
        const discovery = swarm.join(topic, { server: true, client: false })
        await discovery.flushed()
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'join_client') {
        const topic = b4a.from(req.topic, 'hex')
        const discovery = swarm.join(topic, { server: false, client: true })
        await discovery.flushed()
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'listen') {
        await swarm.listen()
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'join_peer') {
        const publicKey = b4a.from(req.publicKey, 'hex')
        swarm.joinPeer(publicKey)
        // Hyperswarm 4.17.0 can leave flush() pending after an explicit
        // connection is already open. Interop is asserted by the connection
        // event and data path instead of that reference bookkeeping bug.
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'find_peer') {
        const publicKey = b4a.from(req.publicKey, 'hex')
        const query = serverDht.findPeer(publicKey)
        const replies = []
        for await (const reply of query) replies.push({
          publicKey: b4a.toString(reply.peer.publicKey, 'hex'),
          relays: reply.peer.relayAddresses.map((addr) => `${addr.host}:${addr.port}`),
          from: `${reply.from.host}:${reply.from.port}`,
          to: reply.to ? `${reply.to.host}:${reply.to.port}` : null
        })
        process.stdout.write(JSON.stringify({ id, ok: true, replies }) + '\n')

      } else if (cmd === 'leave') {
        const topic = b4a.from(req.topic, 'hex')
        await swarm.leave(topic)
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'close_connections') {
        for (const socket of sockets) socket.destroy()
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'send_unordered') {
        const socket = sockets.values().next().value
        if (!socket) throw new Error('no active connection')
        await socket.send(b4a.from(req.payload, 'hex'))
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'try_send_unordered') {
        const socket = sockets.values().next().value
        if (!socket) throw new Error('no active connection')
        socket.trySend(b4a.from(req.payload, 'hex'))
        process.stdout.write(JSON.stringify({ id, ok: true }) + '\n')

      } else if (cmd === 'wait_connection') {
        const socket = await new Promise((resolve) => { connResolve = resolve })
        process.stdout.write(JSON.stringify({
          id,
          ok: true,
          remotePk: b4a.toString(socket.remotePublicKey, 'hex')
        }) + '\n')

      } else if (cmd === 'shutdown') {
        await cleanup()
        process.exit(0)
      }
    } catch (err) {
      process.stdout.write(JSON.stringify({ id, ok: false, error: err.message }) + '\n')
    }
  })

  rl.on('close', async () => {
    await cleanup()
    process.exit(0)
  })

  async function cleanup () {
    try { await swarm.destroy() } catch (_) {}
    try { await node2.destroy() } catch (_) {}
    try { await node1.destroy() } catch (_) {}
    try { await bootstrap.destroy() } catch (_) {}
  }
}

main().catch((err) => {
  process.stderr.write(err.stack + '\n')
  process.exit(1)
})
