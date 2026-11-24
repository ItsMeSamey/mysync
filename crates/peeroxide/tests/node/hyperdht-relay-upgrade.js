'use strict'

const createTestnet = require('hyperdht/testnet')
const RelayServer = require('blind-relay').Server
const b4a = require('b4a')

async function main () {
  const testnet = await createTestnet(32)
  const bootstrap = testnet.bootstrap

  const relayNode = testnet.createNode({ quickFirewall: false, ephemeral: true })
  const serverNode = testnet.createNode({ quickFirewall: false, ephemeral: true })
  await relayNode.fullyBootstrapped()
  await serverNode.fullyBootstrapped()

  const relay = new RelayServer({
    createStream (opts) {
      return relayNode.createRawStream({ ...opts, framed: true })
    }
  })

  const relayTransportServer = relayNode.createServer((socket) => {
    const session = relay.accept(socket, { id: socket.remotePublicKey })
    session.on('error', (err) => process.stderr.write(`relay session error: ${err.message}\n`))
  })
  await relayTransportServer.listen()

  const appServer = serverNode.createServer(
    {
      relayThrough: relayTransportServer.publicKey,
      shareLocalAddress: false
    },
    (socket) => {
      socket.on('error', (err) => process.stderr.write(`app socket error: ${err.message}\n`))
      socket.on('data', (data) => socket.write(data))
      socket.on('end', () => socket.end())
    }
  )
  await appServer.listen()

  process.stdout.write(JSON.stringify({
    ready: true,
    bootstrapHost: bootstrap[0].host,
    bootstrapPort: bootstrap[0].port,
    publicKey: b4a.toString(appServer.publicKey, 'hex')
  }) + '\n')

  const shutdown = async () => {
    try { await appServer.close() } catch (_) {}
    try { await relayTransportServer.close() } catch (_) {}
    try { await relay.close() } catch (_) {}
    try { await testnet.destroy() } catch (_) {}
    process.exit(0)
  }
  process.on('SIGTERM', shutdown)
  process.on('SIGINT', shutdown)
  process.stdin.resume()
  process.stdin.on('end', shutdown)
}

main().catch((err) => {
  process.stderr.write((err.stack || err.message) + '\n')
  process.exit(1)
})
