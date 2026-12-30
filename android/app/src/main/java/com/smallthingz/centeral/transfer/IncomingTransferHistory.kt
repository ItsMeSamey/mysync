package com.smallthingz.centeral.transfer

import android.content.Context
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.util.JsonReader
import android.util.JsonToken
import java.io.ByteArrayOutputStream
import java.io.ByteArrayInputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.FilterInputStream
import java.io.InputStream
import java.io.InputStreamReader
import java.nio.charset.CodingErrorAction
import org.json.JSONArray
import org.json.JSONObject

internal enum class IncomingTransferDecision { Declined, Cancelled }

/** Explicit user decisions survive Provider restarts. One process-lifetime transfer owner writes this store.
 * Session close acknowledgments and committed SAF destinations remain separate records. */
internal class IncomingTransferHistory(context: Context) {
    private val directory = File(transferPrivateRoot(context), "file-transfer-incoming-decisions-v1")
    private val target = File(directory, "decisions.json")
    private val pending = File(directory, "decisions.next")
    private data class Record(val binding: TransferBinding, val decision: IncomingTransferDecision?)

    init {
        if (!directory.exists()) {
            check(directory.mkdir())
            syncPrivateDirectory(directory.parentFile!!)
        }
        check(OsConstants.S_ISDIR(Os.lstat(directory.path).st_mode) && directory.canonicalFile == directory.absoluteFile)
    }

    @Synchronized
    fun decision(binding: TransferBinding): IncomingTransferDecision? = matching(read(), binding)?.decision

    /** Reserve terminal-decision capacity durably before exposing or accepting an incoming offer. */
    @Synchronized
    fun reserve(binding: TransferBinding): IncomingTransferDecision? {
        val records = read()
        matching(records, binding)?.let { return it.decision }
        check(records.size < MAX_RECORDS) {
            "Incoming transfer decision history is full; a new offer cannot be admitted."
        }
        persist(records + Record(binding, null))
        return null
    }

    /** Call before reject/close. A failed network reply cannot undo the user's durable decision. */
    @Synchronized
    fun record(binding: TransferBinding, decision: IncomingTransferDecision): IncomingTransferDecision {
        val records = read()
        val existing = checkNotNull(matching(records, binding)) { "Reserve the incoming offer before recording its decision." }
        existing.decision?.let { return it }
        persist(records.map { if (it == existing) Record(binding, decision) else it })
        return decision
    }

    private fun persist(records: List<Record>) {
        // Validate and budget before opening the pending file. Retain only one compact
        // byte buffer, not a full JSON tree, UTF-16 JSON string and second worst-case copy.
        check(records.size <= MAX_RECORDS)
        val bytes = ByteArrayOutputStream()
        var reservedBytes = HEADER.size + FOOTER.size
        bytes.write(HEADER)
        val seen = mutableSetOf<List<String>>()
        records.forEachIndexed { index, record ->
            require(seen.add(offerIdentity(record.binding))) { "Duplicate incoming transfer identity" }
            val row = encodeRow(record)
            // The previous whole-document roundtrip validated every serialized
            // record before publishing. Preserve that check at bounded row size.
            val decoder = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
            JsonReader(InputStreamReader(ByteArrayInputStream(row), decoder)).use { reader ->
                reader.isLenient = false
                require(decodeRecord(reader) == record && reader.peek() == JsonToken.END_DOCUMENT) {
                    "Incoming history record did not roundtrip exactly"
                }
            }
            reservedBytes = budget(reservedBytes, index, row.size, record.decision)
            if (index != 0) bytes.write(','.code)
            bytes.write(row)
        }
        bytes.write(FOOTER)
        val fd = Os.open(pending.path, OsConstants.O_WRONLY or OsConstants.O_CREAT or OsConstants.O_EXCL or
            OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 384)
        FileOutputStream(fd).use { bytes.writeTo(it); it.fd.sync() }
        syncPrivateDirectory(directory)
        Os.rename(pending.path, target.path)
        syncPrivateDirectory(directory)
    }

    private fun encodeRow(record: Record): ByteArray =
        JSONObject().put("binding", record.binding.toJson())
            .put("decision", record.decision?.name?.lowercase() ?: "reserved")
            .toString().toByteArray(Charsets.UTF_8)

    private fun budget(previous: Int, index: Int, rowBytes: Int, decision: IncomingTransferDecision?): Int {
        // A reserved decision occupies one more ASCII byte when settled to "cancelled".
        // Keep the exact canonical wire size including envelope and separators.
        val count = previous + rowBytes + (if (index == 0) 0 else 1) +
            (if (decision == null) RESERVED_EXTRA_BYTES else 0)
        check(count <= MAX_BYTES) {
            "Incoming transfer decision history is full; the new reservation or decision was not saved."
        }
        return count
    }

    private fun offerIdentity(binding: TransferBinding): List<String> =
        listOf(binding.appId, binding.localAccount, binding.peerAccount, binding.peerDevice, binding.offer.id)

    private fun matching(records: List<Record>, binding: TransferBinding): Record? {
        val existing = records.singleOrNull { sameOfferIdentity(it.binding, binding) } ?: return null
        require(existing.binding == binding) { "The incoming offer changed its immutable file metadata." }
        return existing
    }

    private fun sameOfferIdentity(left: TransferBinding, right: TransferBinding): Boolean =
        left.appId == right.appId && left.localAccount == right.localAccount &&
            left.peerAccount == right.peerAccount && left.peerDevice == right.peerDevice && left.offer.id == right.offer.id

    private fun read(): List<Record> {
        val committed = if (present(target)) parseFile(target) else emptyList()
        if (!present(pending)) return committed
        val prepared = parseFile(pending)
        // Recovery may add reservations or settle them, but cannot remove any identity or terminal decision.
        val byBinding = prepared.associateBy { it.binding }
        committed.forEach { old ->
            val next = byBinding[old.binding]
            require(next != null && (old.decision == null || old.decision == next.decision)) {
                "Pending incoming history would discard a reservation or terminal decision."
            }
        }
        val fd = Os.open(pending.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0)
        try { Os.fsync(fd) } finally { Os.close(fd) }
        Os.rename(pending.path, target.path)
        syncPrivateDirectory(directory)
        return prepared
    }

    private fun present(file: File): Boolean = try { Os.lstat(file.path); true } catch (failure: ErrnoException) {
        if (failure.errno == OsConstants.ENOENT) false else throw failure
    }

    private fun parseFile(file: File): List<Record> {
        val stat = Os.lstat(file.path)
        check(OsConstants.S_ISREG(stat.st_mode) && file.canonicalFile == file.absoluteFile && stat.st_size <= MAX_BYTES)
        val fd = Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0)
        return FileInputStream(fd).use { input ->
            val decoder = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
            // Count bytes actually read as well as the lstat size. Only each strict row
            // is materialized, not all rows as JSON plus a decoded copy of the file.
            JsonReader(InputStreamReader(BoundedInput(input), decoder)).use { reader ->
                reader.isLenient = false
                parse(reader)
            }
        }
    }

    private class BoundedInput(input: InputStream) : FilterInputStream(input) {
        private var consumed = 0
        private fun count(amount: Int): Int {
            if (amount > 0) {
                consumed += amount
                check(consumed <= MAX_BYTES) { "Incoming history exceeds its byte bound" }
            }
            return amount
        }
        override fun read(): Int = super.read().also { if (it >= 0) count(1) }
        override fun read(buffer: ByteArray, offset: Int, length: Int): Int =
            count(super.read(buffer, offset, length))
    }

    private fun parse(reader: JsonReader): List<Record> {
        val rootKeys = mutableSetOf<String>()
        val records = mutableListOf<Record>()
        val seen = mutableSetOf<List<String>>()
        var reservedBytes = HEADER.size + FOOTER.size
        reader.beginObject()
        while (reader.hasNext()) {
            val key = reader.nextName()
            require(rootKeys.add(key)) { "Duplicate incoming history field" }
            when (key) {
                "version" -> require(readJson(reader, 1) == 1L) { "Invalid incoming history version" }
                "incoming" -> {
                    reader.beginArray()
                    while (reader.hasNext()) {
                        require(records.size < MAX_RECORDS) { "Incoming history exceeds its record bound" }
                        val record = decodeRecord(reader)
                        require(seen.add(offerIdentity(record.binding))) { "Duplicate incoming transfer identity" }
                        reservedBytes = budget(reservedBytes, records.size, encodeRow(record).size, record.decision)
                        records.add(record)
                    }
                    reader.endArray()
                }
                else -> error("Unknown incoming history field")
            }
        }
        reader.endObject()
        require(rootKeys == setOf("version", "incoming") && reader.peek() == JsonToken.END_DOCUMENT)
        return records
    }

    private fun decodeRecord(reader: JsonReader): Record {
        val row = readJson(reader, 2) as? JSONObject ?: error("Invalid incoming history row")
        require(row.keys().asSequence().toSet() == setOf("binding", "decision"))
        val binding = TransferBinding.fromJson(row.getJSONObject("binding"))
        val decision = when (row.transferString("decision")) {
            "reserved" -> null
            "declined" -> IncomingTransferDecision.Declined
            "cancelled" -> IncomingTransferDecision.Cancelled
            else -> error("Unknown incoming transfer decision")
        }
        return Record(binding, decision)
    }

    private fun readJson(reader: JsonReader, depth: Int): Any {
        require(depth <= 6) { "Incoming history nesting exceeds its bound" }
        return when (reader.peek()) {
            JsonToken.BEGIN_OBJECT -> {
                val value = JSONObject()
                val seen = mutableSetOf<String>()
                reader.beginObject()
                while (reader.hasNext()) {
                    val key = reader.nextName()
                    require(seen.add(key)) { "Duplicate incoming history field" }
                    value.put(key, readJson(reader, depth + 1))
                }
                reader.endObject()
                value
            }
            JsonToken.BEGIN_ARRAY -> {
                val value = JSONArray()
                reader.beginArray()
                while (reader.hasNext()) value.put(readJson(reader, depth + 1))
                reader.endArray()
                value
            }
            JsonToken.STRING -> reader.nextString()
            JsonToken.NUMBER -> reader.nextString().let {
                require(UNSIGNED_INTEGER.matches(it))
                it.toLongOrNull() ?: error("Incoming history integer exceeds its bound")
            }
            else -> error("Invalid incoming history value")
        }
    }


    companion object {
        private const val MAX_BYTES = 4 * 1024 * 1024
        private const val MAX_RECORDS = 4096
        private val HEADER = "{\"version\":1,\"incoming\":[".toByteArray(Charsets.UTF_8)
        private val FOOTER = "]}".toByteArray(Charsets.UTF_8)
        private val RESERVED_EXTRA_BYTES = "cancelled".length - "reserved".length
        private val UNSIGNED_INTEGER = Regex("0|[1-9][0-9]*")
    }
}
