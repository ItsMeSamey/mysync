package com.smallthingz.centeral.transfer

import android.util.JsonReader
import android.util.JsonToken
import java.io.StringReader
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.security.MessageDigest
import java.util.Locale
import org.json.JSONObject

internal const val TRANSFER_PROTOCOL = "centeral.file-transfer.v1"
internal const val OFFER_METADATA_KEY = "centeral.file_transfer.offer.v1"
internal const val MAX_TRANSFER_CHUNK = 64 * 1024
internal const val MAX_TRANSFER_FRAME = MAX_TRANSFER_CHUNK + 17
// Sender policy: CTF1 Chunk overhead fits the current 65,536-byte reliable session payload.
// Keep receiver/codec maxima above unchanged for existing senders. Matches Rust PREFERRED_CHUNK_BYTES.
internal const val PREFERRED_TRANSFER_CHUNK = MAX_TRANSFER_CHUNK - 17
private val HEX_32 = Regex("[0-9a-f]{32}")
private val HEX_64 = Regex("[0-9a-f]{64}")

internal fun transferSha256(bytes: ByteArray): String =
    MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it.toInt() and 255) }

internal fun validTransferFileName(name: String): Boolean {
    if (name.isEmpty() || name.toByteArray(Charsets.UTF_8).size > 255 || name in setOf(".", "..") ||
        name.last() == '.' || name.last() == ' ' || name.any { it.isISOControl() || it in "/\\:<>\"|?*" }) return false
    var index = 0
    while (index < name.length) {
        val ch = name[index++]
        if (Character.isHighSurrogate(ch)) {
            if (index == name.length || !Character.isLowSurrogate(name[index++])) return false
        } else if (Character.isLowSurrogate(ch)) return false
    }
    val stem = name.substringBefore('.').uppercase(Locale.ROOT)
    return stem !in setOf("CON", "PRN", "AUX", "NUL") &&
        !Regex("(?:COM|LPT)[1-9]").matches(stem)
}

private fun JSONObject.exactKeys(vararg names: String) {
    require(keys().asSequence().toSet() == names.toSet()) { "Invalid transfer fields" }
}

internal fun JSONObject.transferLong(name: String): Long {
    val value = get(name)
    require(value is Long || value is Int) { "Invalid transfer integer" }
    return (value as Number).toLong().also { require(it >= 0) { "Transfer size exceeds Android limits" } }
}

internal fun JSONObject.transferString(name: String): String =
    (get(name) as? String) ?: error("Invalid transfer string")

internal data class TransferOffer(val id: String, val fileName: String, val size: Long, val sha256: String) {
    init { validate() }
    fun validate() {
        require(HEX_32.matches(id) && HEX_64.matches(sha256) && size >= 0 && validTransferFileName(fileName)) {
            "Invalid file transfer offer"
        }
    }
    fun toJson(): JSONObject = JSONObject().put("id", id).put("file_name", fileName)
        .put("size", size).put("sha256", sha256)
    fun metadata(): JSONObject = JSONObject().put(OFFER_METADATA_KEY, toJson().toString())
    companion object {
        fun fromJson(value: JSONObject): TransferOffer {
            value.exactKeys("id", "file_name", "size", "sha256")
            return TransferOffer(value.transferString("id"), value.transferString("file_name"),
                value.transferLong("size"), value.transferString("sha256"))
        }
        fun fromMetadata(metadata: JSONObject): TransferOffer {
            val text = metadata.get(OFFER_METADATA_KEY)
            require(text is String && text.toByteArray(Charsets.UTF_8).size <= 2048) { "Invalid transfer offer metadata" }
            // JSONObject alone collapses duplicate fields and accepts non-JSON syntax.
            // Keep the wire offer as strict as the SDK's deny_unknown_fields struct.
            return JsonReader(StringReader(text)).use { reader ->
                reader.isLenient = false
                reader.beginObject()
                val seen = mutableSetOf<String>()
                var id: String? = null
                var fileName: String? = null
                var size: Long? = null
                var sha256: String? = null
                while (reader.hasNext()) {
                    val key = reader.nextName()
                    require(key in setOf("id", "file_name", "size", "sha256") && seen.add(key)) {
                        "Invalid transfer offer fields"
                    }
                    if (key == "size") {
                        require(reader.peek() == JsonToken.NUMBER) { "Invalid transfer integer" }
                        val number = reader.nextString()
                        require(Regex("0|[1-9][0-9]*").matches(number)) { "Invalid transfer integer" }
                        size = number.toLongOrNull()
                            ?: error("Transfer size exceeds Android limits")
                    } else {
                        require(reader.peek() == JsonToken.STRING) { "Invalid transfer string" }
                        when (key) {
                            "id" -> id = reader.nextString()
                            "file_name" -> fileName = reader.nextString()
                            "sha256" -> sha256 = reader.nextString()
                        }
                    }
                }
                reader.endObject()
                require(reader.peek() == JsonToken.END_DOCUMENT) { "Trailing transfer offer content" }
                require(seen == setOf("id", "file_name", "size", "sha256")) { "Missing transfer offer fields" }
                TransferOffer(requireNotNull(id), requireNotNull(fileName), requireNotNull(size), requireNotNull(sha256))
            }
        }
    }
}

internal data class TransferBinding(
    val appId: String, val localAccount: String, val peerAccount: String, val peerDevice: String,
    val offer: TransferOffer,
) {
    init {
        require(appId in setOf("com.smallthingz.centeral.files", "com.smallthingz.centeral.files.qa"))
        require(listOf(localAccount, peerAccount, peerDevice).all(HEX_64::matches))
        offer.validate()
    }
    fun storageKey(): String = transferSha256(listOf(appId, localAccount, peerAccount, peerDevice,
        offer.id, offer.fileName, offer.size.toString(), offer.sha256).joinToString("\n").toByteArray(Charsets.UTF_8))
    fun toJson(): JSONObject = JSONObject().put("app_id", appId).put("local_account", localAccount)
        .put("peer_account", peerAccount).put("peer_device", peerDevice).put("offer", offer.toJson())
    companion object {
        fun fromJson(value: JSONObject): TransferBinding {
            value.exactKeys("app_id", "local_account", "peer_account", "peer_device", "offer")
            return TransferBinding(value.transferString("app_id"), value.transferString("local_account"),
                value.transferString("peer_account"), value.transferString("peer_device"),
                TransferOffer.fromJson(value.getJSONObject("offer")))
        }
    }
}

internal sealed interface TransferFrame {
    data class Chunk(val offset: Long, val bytes: ByteArray) : TransferFrame
    data class Checkpoint(val nextOffset: Long) : TransferFrame
    data object Finish : TransferFrame
    data object Complete : TransferFrame
    data object Cancel : TransferFrame

    fun encode(): ByteArray {
        val payloadLength = when (this) {
            is Chunk -> {
                require(offset >= 0 && bytes.isNotEmpty() && bytes.size <= MAX_TRANSFER_CHUNK)
                9 + bytes.size
            }
            is Checkpoint -> { require(nextOffset >= 0); 9 }
            else -> 1
        }
        val frame = this
        return ByteBuffer.allocate(8 + payloadLength).order(ByteOrder.BIG_ENDIAN).apply {
            put(byteArrayOf(67, 84, 70, 49)); putInt(payloadLength)
            when (frame) {
                is Chunk -> { put(0.toByte()); putLong(frame.offset); put(frame.bytes) }
                is Checkpoint -> { put(1.toByte()); putLong(frame.nextOffset) }
                Finish -> put(2.toByte())
                Complete -> put(3.toByte())
                Cancel -> put(4.toByte())
            }
        }.array()
    }

    companion object {
        fun decode(bytes: ByteArray): TransferFrame {
            require(bytes.size in 9..MAX_TRANSFER_FRAME)
            val buffer = ByteBuffer.wrap(bytes).order(ByteOrder.BIG_ENDIAN)
            require(buffer.int == 0x43544631 && buffer.int == bytes.size - 8) { "Invalid transfer frame header" }
            return when (buffer.get().toInt()) {
                0 -> {
                    require(bytes.size > 17)
                    val offset = buffer.long.also { require(it >= 0) }
                    Chunk(offset, ByteArray(buffer.remaining()).also { buffer.get(it) })
                }
                1 -> { require(bytes.size == 17); Checkpoint(buffer.long.also { require(it >= 0) }) }
                2 -> { require(bytes.size == 9); Finish }
                3 -> { require(bytes.size == 9); Complete }
                4 -> { require(bytes.size == 9); Cancel }
                else -> error("Invalid transfer frame tag")
            }
        }
    }
}

/** Mirrors the SDK framing limits. An invalid stream cannot resynchronize. */
internal class TransferFrameDecoder {
    private var pending = ByteArray(0)
    private var failed = false
    private var closed = false
    fun push(fragment: ByteArray): List<TransferFrame> = try {
        decodeFragment(fragment)
    } catch (failure: Exception) {
        pending = ByteArray(0)
        failed = true
        throw failure
    }

    private fun decodeFragment(fragment: ByteArray): List<TransferFrame> {
        check(!failed && !closed)
        require(fragment.size <= MAX_TRANSFER_FRAME && pending.size + fragment.size <= MAX_TRANSFER_FRAME * 2)
        if (pending.isEmpty() && fragment.size >= 8 &&
            ByteBuffer.wrap(fragment).getInt(4) == fragment.size - 8) {
            // decode validates the header and returns an independently owned chunk.
            return listOf(TransferFrame.decode(fragment))
        }
        pending += fragment
        val frames = mutableListOf<TransferFrame>()
        var consumed = 0
        while (pending.size - consumed >= 8) {
            val header = ByteBuffer.wrap(pending, consumed, 8).order(ByteOrder.BIG_ENDIAN)
            require(header.int == 0x43544631)
            val length = header.int
            require(length in 1..(MAX_TRANSFER_FRAME - 8))
            if (pending.size - consumed < length + 8) break
            frames += TransferFrame.decode(pending.copyOfRange(consumed, consumed + length + 8))
            consumed += length + 8
        }
        pending = pending.copyOfRange(consumed, pending.size)
        return frames
    }

    fun finish() {
        val valid = !failed && !closed && pending.isEmpty()
        closed = true
        check(valid) { "Incomplete or closed transfer stream" }
    }
}
