const surface = require('./surface-lib')
const UDX = require('udx-native')
const DHT = require('hyperdht')
const Hyperswarm = require('hyperswarm')

;(async () => {
  const udx = new UDX()
  const socket = udx.createSocket()
  const stream = udx.createStream(1)
  const dht = new DHT({ bootstrap: [] })
  const server = dht.createServer()
  const swarm = new Hyperswarm({ bootstrap: [] })
  process.stdout.write(JSON.stringify({
    udx: surface(udx),
    udxStatic: surface.statics(UDX),
    udxSocket: surface(socket),
    udxStream: surface(stream),
    hyperdht: surface(dht),
    hyperdhtStatic: surface.statics(DHT),
    hyperdhtServer: surface(server),
    hyperswarm: surface(swarm),
    hyperswarmStatic: surface.statics(Hyperswarm)
  }) + '\n')
  stream.destroy()
  socket.close()
  await server.close()
  await dht.destroy()
  await swarm.destroy()
})().catch(err => { console.error(err); process.exitCode = 1 })
