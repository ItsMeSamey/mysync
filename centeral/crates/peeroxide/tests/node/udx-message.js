'use strict'

const UDX = require('udx-native')
const readline = require('readline')

const udx = new UDX()
const socket = udx.createSocket()
socket.bind(0, '127.0.0.1')

const LOCAL_ID = 1
const REMOTE_ID = 2
process.stdout.write(JSON.stringify({
  port: socket.address().port,
  localId: LOCAL_ID,
  remoteId: REMOTE_ID
}) + '\n')

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
rl.once('line', async (line) => {
  const info = JSON.parse(line)
  const stream = udx.createStream(LOCAL_ID)
  let gotMessage = false
  let gotOrdered = false

  stream.on('error', (err) => {
    process.stderr.write(`UDX stream error: ${err.message}\n`)
  })

  stream.on('message', (data) => {
    gotMessage = true
    process.stdout.write(JSON.stringify({
      event: 'message',
      payload: data.toString('hex')
    }) + '\n')
    maybeDone()
  })

  stream.on('data', (data) => {
    gotOrdered = true
    process.stdout.write(JSON.stringify({
      event: 'data',
      payload: data.toString('hex')
    }) + '\n')
    maybeDone()
  })

  stream.connect(socket, REMOTE_ID, info.port, '127.0.0.1')
  process.stdout.write(JSON.stringify({ ready: true }) + '\n')

  await stream.send(Buffer.from('node-message'))
  stream.write(Buffer.from('node-ordered'))

  function maybeDone () {
    if (!gotMessage || !gotOrdered) return
    setTimeout(() => {
      stream.destroy()
      socket.close()
      process.exit(0)
    }, 50)
  }
})
