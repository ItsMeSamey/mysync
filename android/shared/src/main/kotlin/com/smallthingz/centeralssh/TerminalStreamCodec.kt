package com.smallthingz.centeralssh

import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.nio.ByteBuffer
import java.nio.charset.CharacterCodingException
import java.nio.charset.CodingErrorAction

internal enum class TerminalProtocol {
    LEGACY, PTY_V1;

    companion object {
        fun fromAdvertisement(value: String?): TerminalProtocol = when (value) {
            null -> LEGACY
            TerminalStreamCodec.PROTOCOL -> PTY_V1
            else -> throw IllegalArgumentException(
                "This terminal protocol is not supported. Update Centeral before connecting.")
        }
    }
}

internal data class TerminalSize(val columns: Int, val rows: Int) {
    init {
        require(columns in 1..TerminalStreamCodec.MAX_DIMENSION &&
            rows in 1..TerminalStreamCodec.MAX_DIMENSION) {
            "Terminal dimensions are outside the supported range"
        }
    }
}

internal sealed interface TerminalServerFrame {
    data class Ready(val size: TerminalSize) : TerminalServerFrame
    data class Output(val bytes: ByteArray) : TerminalServerFrame
    data class Exited(val code: Int?) : TerminalServerFrame
    data class Error(val message: String) : TerminalServerFrame
}

/** Wire format shared with centeral_sdk::terminal_stream, never auto-detected on legacy streams. */
internal object TerminalStreamCodec {
    const val PROTOCOL = "centeral.pty.v1"
    const val VERSION = 1
    const val MAX_DATA_BYTES = 64 * 1024
    const val MAX_ERROR_BYTES = 1024
    const val MAX_DIMENSION = 4096
    private const val MAX_FRAME_BODY_BYTES = MAX_DATA_BYTES + 1

    fun encodeHello(size: TerminalSize): ByteArray = frame(0x01,
        ByteBuffer.allocate(6).putShort(VERSION.toShort())
            .putShort(size.columns.toShort()).putShort(size.rows.toShort()).array())

    fun encodeInput(bytes: ByteArray): ByteArray {
        require(bytes.isNotEmpty() && bytes.size <= MAX_DATA_BYTES) {
            "Terminal data frame is empty or exceeds its bound"
        }
        return frame(0x02, bytes)
    }

    fun encodeResize(size: TerminalSize): ByteArray = frame(0x03,
        ByteBuffer.allocate(4).putShort(size.columns.toShort()).putShort(size.rows.toShort()).array())

    /** One canonical EOF-key event, not a write half-close or a promise that the shell exits. */
    fun encodeEndInput(): ByteArray = frame(0x04, byteArrayOf())

    /**
     * Returns null only before the first prefix byte. The caller owns negotiation order and
     * stream closure; beforeRead can refresh a socket timeout against one absolute deadline.
     */
    fun readServer(input: InputStream, beforeRead: () -> Unit = {}): TerminalServerFrame? {
        beforeRead()
        val first = input.read()
        if (first < 0) return null
        val prefix = ByteArray(4)
        prefix[0] = first.toByte()
        readFully(input, prefix, 1, 3, beforeRead)
        val length = ((prefix[0].toLong() and 0xff) shl 24) or
            ((prefix[1].toLong() and 0xff) shl 16) or
            ((prefix[2].toLong() and 0xff) shl 8) or
            (prefix[3].toLong() and 0xff)
        if (length !in 1..MAX_FRAME_BODY_BYTES.toLong()) {
            throw IOException("Terminal frame length is outside its bound")
        }
        val body = ByteArray(length.toInt())
        readFully(input, body, 0, body.size, beforeRead)
        return when (body[0].toInt() and 0xff) {
            0x81 -> decodeReady(body)
            0x82 -> {
                if (body.size == 1) throw IOException("Terminal output frame is empty")
                TerminalServerFrame.Output(body.copyOfRange(1, body.size))
            }
            0x83 -> when {
                body.size == 2 && body[1].toInt() == 0 -> TerminalServerFrame.Exited(null)
                body.size == 6 && body[1].toInt() == 1 ->
                    TerminalServerFrame.Exited(ByteBuffer.wrap(body, 2, 4).int)
                else -> throw IOException("Invalid terminal exit status")
            }
            0x84 -> decodeError(body)
            else -> throw IOException("Invalid server terminal frame")
        }
    }

    private fun decodeReady(body: ByteArray): TerminalServerFrame.Ready {
        if (body.size != 7) throw IOException("Invalid terminal negotiation frame")
        val values = ByteBuffer.wrap(body, 1, 6)
        val version = values.short.toInt() and 0xffff
        if (version != VERSION) throw IOException("Unsupported terminal stream version")
        val columns = values.short.toInt() and 0xffff
        val rows = values.short.toInt() and 0xffff
        if (columns !in 1..MAX_DIMENSION || rows !in 1..MAX_DIMENSION) {
            throw IOException("Terminal dimensions are outside the supported range")
        }
        return TerminalServerFrame.Ready(TerminalSize(columns, rows))
    }

    private fun decodeError(body: ByteArray): TerminalServerFrame.Error {
        val length = body.size - 1
        if (length !in 1..MAX_ERROR_BYTES) throw IOException("Terminal error is empty or exceeds its bound")
        val decoder = Charsets.UTF_8.newDecoder()
            .onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT)
        val text = try {
            decoder.decode(ByteBuffer.wrap(body, 1, length)).toString()
        } catch (failure: CharacterCodingException) {
            throw IOException("Terminal error is not UTF-8", failure)
        }
        return TerminalServerFrame.Error(text)
    }

    private fun frame(tag: Int, payload: ByteArray): ByteArray =
        ByteBuffer.allocate(payload.size + 5).putInt(payload.size + 1)
            .put(tag.toByte()).put(payload).array()

    private fun readFully(input: InputStream, bytes: ByteArray, start: Int, count: Int, beforeRead: () -> Unit) {
        var offset = start
        val end = start + count
        while (offset < end) {
            beforeRead()
            val read = input.read(bytes, offset, end - offset)
            if (read < 0) throw EOFException("Terminal frame ended before all bytes arrived")
            if (read == 0) {
                // An unusual stream may make no bulk progress. A single read avoids a busy loop.
                beforeRead()
                val value = input.read()
                if (value < 0) throw EOFException("Terminal frame ended before all bytes arrived")
                bytes[offset++] = value.toByte()
            } else {
                offset += read
            }
        }
    }
}
