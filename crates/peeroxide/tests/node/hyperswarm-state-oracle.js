'use strict'

const DHT = require('hyperdht')
const Hyperswarm = require('hyperswarm')

async function main () {
  const bootstrap = new DHT({ ephemeral: false, firewalled: false, host: '127.0.0.1', port: 0, bootstrap: [] })
  await bootstrap.fullyBootstrapped()
  const bs = [{ host: '127.0.0.1', port: bootstrap.address().port }]
  const node1 = new DHT({ ephemeral: false, firewalled: false, host: '127.0.0.1', bootstrap: bs })
  const node2 = new DHT({ ephemeral: false, firewalled: false, host: '127.0.0.1', bootstrap: bs })
  await node1.fullyBootstrapped()
  await node2.fullyBootstrapped()

  const serverDht = new DHT({ host: '127.0.0.1', bootstrap: bs })
  const clientDht = new DHT({ host: '127.0.0.1', bootstrap: bs })
  await serverDht.fullyBootstrapped()
  await clientDht.fullyBootstrapped()
  const server = new Hyperswarm({ dht: serverDht })
  const client = new Hyperswarm({ dht: clientDht })
  server.on('connection', socket => socket.on('error', () => {}))

  const result = {
    sameServerDht: server.dht === serverDht,
    sameClientDht: client.dht === clientDht,
    initial: { peers: client.peers.size, connections: client.connections.size }
  }

  await server.listen()
  let socket = null
  const connected = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('Hyperswarm connection timeout')), 8000)
    client.once('connection', conn => {
      clearTimeout(timer)
      socket = conn
      conn.on('error', () => {})
      resolve()
    })
  })
  client.joinPeer(server.keyPair.publicKey)
  await connected
  result.connected = { peers: client.peers.size, connections: client.connections.size }

  const closed = new Promise(resolve => socket.once('close', resolve))
  socket.destroy()
  await closed
  await new Promise(resolve => setTimeout(resolve, 30))
  result.closed = { peers: client.peers.size, connections: client.connections.size }

  await client.destroy()
  result.clientDhtDestroyed = clientDht.destroyed
  await server.destroy()
  result.serverDhtDestroyed = serverDht.destroyed
  await node2.destroy()
  await node1.destroy()
  await bootstrap.destroy()
  process.stdout.write(JSON.stringify(result) + '\n')
}

main().catch(err => {
  console.error(err)
  process.exitCode = 1
})
