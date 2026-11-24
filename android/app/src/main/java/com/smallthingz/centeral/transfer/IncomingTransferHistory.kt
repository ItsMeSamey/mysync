package com.smallthingz.centeral.transfer

import android.content.Context
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.util.JsonReader
import android.util.JsonToken
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.StringReader
import java.nio.ByteBuffer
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
        // Reserved rows are budgeted as the longest terminal spelling, so recording a decision
        // never needs more capacity than was committed at admission.
        check(encode(records, reserveMaximum = true).size <= MAX_BYTES) {
            "Incoming transfer decision history is full; the new reservation or decision was not saved."
        }
        val bytes = encode(records)
        parse(bytes)
        val fd = Os.open(pending.path, OsConstants.O_WRONLY or OsConstants.O_CREAT or OsConstants.O_EXCL or
            OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 384)
        FileOutputStream(fd).use { it.write(bytes); it.fd.sync() }
        syncPrivateDirectory(directory)
        Os.rename(pending.path, target.path)
        syncPrivateDirectory(directory)
    }

    private fun encode(records: List<Record>, reserveMaximum: Boolean = false): ByteArray {
        val rows = JSONArray()
        records.forEach {
            val decision = it.decision?.name?.lowercase() ?: if (reserveMaximum) "cancelled" else "reserved"
            rows.put(JSONObject().put("binding", it.binding.toJson()).put("decision", decision))
        }
        return JSONObject().put("version", 1).put("incoming", rows).toString().toByteArray(Charsets.UTF_8)
    }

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
            val bytes = ByteArrayOutputStream()
            val buffer = ByteArray(8192)
            while (true) {
                val count = input.read(buffer)
                if (count < 0) break
                check(bytes.size() + count <= MAX_BYTES)
                bytes.write(buffer, 0, count)
            }
            parse(bytes.toByteArray())
        }
    }

    private fun parse(bytes: ByteArray): List<Record> {
        val text = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT).decode(ByteBuffer.wrap(bytes)).toString()
        val value = JsonReader(StringReader(text)).use { reader ->
            reader.isLenient = false
            val root = readJson(reader, 0) as? JSONObject ?: error("Invalid incoming transfer history")
            require(reader.peek() == JsonToken.END_DOCUMENT)
            root
        }
        require(value.keys().asSequence().toSet() == setOf("version", "incoming") && value.transferLong("version") == 1L)
        val rows = value.getJSONArray("incoming")
        require(rows.length() <= MAX_RECORDS)
        val seen = mutableSetOf<List<String>>()
        val records = List(rows.length()) { index ->
            val row = rows.getJSONObject(index)
            require(row.keys().asSequence().toSet() == setOf("binding", "decision"))
            val binding = TransferBinding.fromJson(row.getJSONObject("binding"))
            require(seen.add(listOf(binding.appId, binding.localAccount, binding.peerAccount, binding.peerDevice, binding.offer.id))) {
                "Duplicate incoming transfer identity"
            }
            val decision = when (row.transferString("decision")) {
                "reserved" -> null
                "declined" -> IncomingTransferDecision.Declined
                "cancelled" -> IncomingTransferDecision.Cancelled
                else -> error("Unknown incoming transfer decision")
            }
            Record(binding, decision)
        }
        require(encode(records, reserveMaximum = true).size <= MAX_BYTES) { "Incoming reservations exceed their durable byte budget." }
        return records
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
                require(Regex("0|[1-9][0-9]*").matches(it))
                it.toLongOrNull() ?: error("Incoming history integer exceeds its bound")
            }
            else -> error("Invalid incoming history value")
        }
    }


    companion object {
        private const val MAX_BYTES = 4 * 1024 * 1024
        private const val MAX_RECORDS = 4096
    }
}
