package com.smallthingz.centeralssh

import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.InetSocketAddress
import java.util.concurrent.TimeUnit
import java.util.concurrent.Executors

object LocalShellServer {
    private val workers = Executors.newCachedThreadPool()
    private var process: Process? = null
    private var port: Int = 0

    @Synchronized
    fun start(): Int {
        process?.takeIf { it.isAlive }?.let { return port }
        port = (38_200..38_299).firstOrNull(::isAvailable)
            ?: error("No loopback port is available for the system shell")
        val server = ProcessBuilder(
            "/system/bin/nc",
            "-s", "127.0.0.1",
            "-p", port.toString(),
            "-L", "-E", // Toybox -E forwards the executed shell's stderr to its socket.
            "/system/bin/sh", "-i",
        )
            .redirectErrorStream(true)
            .start()
            .also { server ->
                workers.execute {
                    val buffer = ByteArray(8 * 1024)
                    val output = server.inputStream
                    runCatching { output.use { while (it.read(buffer) >= 0) { } } }
                }
            }
        process = server
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (server.isAlive && System.nanoTime() < deadline) {
            val ready = runCatching {
                Socket().use { it.connect(InetSocketAddress("127.0.0.1", port), 100) }
                true
            }.getOrDefault(false)
            if (ready && server.isAlive) return port
            Thread.sleep(25)
        }
        stop()
        error("Could not start the local system shell listener")
    }

    @Synchronized
    fun stop() {
        val server = process ?: return
        server.destroy()
        if (!server.waitFor(2, TimeUnit.SECONDS)) {
            server.destroyForcibly()
            check(server.waitFor(2, TimeUnit.SECONDS)) { "Could not stop the local shell listener" }
        }
        process = null
        port = 0
    }

    private fun isAvailable(candidate: Int): Boolean = runCatching {
        ServerSocket(candidate, 1, InetAddress.getLoopbackAddress()).use { }
        true
    }.getOrDefault(false)
}
