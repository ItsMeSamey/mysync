package com.smallthingz.centeral.transfer

import android.content.Context
import android.system.Os
import android.system.OsConstants
import android.system.ErrnoException
import android.util.JsonReader
import android.util.JsonToken
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.ByteArrayOutputStream
import java.io.StringReader
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
import org.json.JSONArray
import org.json.JSONObject

/** One process-lifetime transfer owner uses this store, including across account retirement.
 * Sender selection history is separate from the receive-byte checkpoint journal. */
internal class TransferQueueStore(context: Context) {
    private val directory = File(transferPrivateRoot(context), "file-transfer-selections-v1")
    private val target = File(directory, "queue.json")
    private val pending = File(directory, "queue.next")
    private var observedCommittedFile = false
    init {
        if (!directory.exists()) {
            check(directory.mkdir())
            syncPrivateDirectory(directory.parentFile!!)
        }
        check(OsConstants.S_ISDIR(Os.lstat(directory.path).st_mode) && directory.canonicalFile == directory.absoluteFile)
    }
    @Synchronized
    fun read(): List<JSONObject> = readSnapshot().getJSONArray("outgoing").let { records ->
        List(records.length()) { records.getJSONObject(it) }
    }
    @Synchronized
    fun readSnapshot(): JSONObject {
        val exists = present(target)
        check(exists || !observedCommittedFile) { "Transfer history disappeared" }
        val committed = if (exists) parseFile(target).also { observedCommittedFile = true }
            else JSONObject().put("version", 2).put("outgoing", JSONArray()).put("operations", JSONArray())
        if (!present(pending)) return committed
        // A complete pending snapshot is the newer write intent. Partial or unrecognized
        // evidence is deliberately left intact and blocks further writes.
        val prepared = parseFile(pending)
        val fd = Os.open(pending.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0)
        try { Os.fsync(fd) } finally { Os.close(fd) }
        Os.rename(pending.path, target.path)
        syncPrivateDirectory(directory)
        observedCommittedFile = true
        return prepared
    }
    @Synchronized
    fun write(records: List<JSONObject>) {
        writeSnapshot(readSnapshot().put("outgoing", JSONArray(records)))
    }
    @Synchronized
    fun writeSnapshot(value: JSONObject) {
        readSnapshot()
        val bytes = value.toString().toByteArray(Charsets.UTF_8)
        check(bytes.size <= 4 * 1024 * 1024) { "Transfer history is full" }
        parse(bytes)
        val fd = Os.open(pending.path, OsConstants.O_WRONLY or OsConstants.O_CREAT or
            OsConstants.O_EXCL or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 384)
        FileOutputStream(fd).use { it.write(bytes); it.fd.sync() }
        syncPrivateDirectory(directory)
        Os.rename(pending.path, target.path)
        syncPrivateDirectory(directory)
        observedCommittedFile = true
    }
    private fun present(file: File): Boolean = try { Os.lstat(file.path); true } catch (failure: ErrnoException) {
        if (failure.errno == OsConstants.ENOENT) false else throw failure
    }
    private fun parseFile(file: File): JSONObject {
        val stat = Os.lstat(file.path)
        check(OsConstants.S_ISREG(stat.st_mode) && file.canonicalFile == file.absoluteFile)
        check(stat.st_size <= 4 * 1024 * 1024) { "Transfer history exceeds its read bound" }
        val fd = Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0)
        return FileInputStream(fd).use { input ->
            val output = ByteArrayOutputStream()
            val buffer = ByteArray(8192)
            while (true) {
                val count = input.read(buffer)
                if (count < 0) break
                check(output.size() + count <= 4 * 1024 * 1024) { "Transfer history exceeds its read bound" }
                output.write(buffer, 0, count)
            }
            parse(output.toByteArray())
        }
    }
    private fun parse(bytes: ByteArray): JSONObject {
        val text = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT).decode(ByteBuffer.wrap(bytes)).toString()
        val value = JsonReader(StringReader(text)).use { reader ->
            reader.isLenient = false
            val parsed = readJson(reader, 0) as? JSONObject ?: error("Invalid transfer history")
            require(reader.peek() == JsonToken.END_DOCUMENT)
            parsed
        }
        val version = value.transferLong("version")
        require(version == 1L || version == 2L)
        require(value.keys().asSequence().toSet() == if (version == 1L) setOf("version", "outgoing")
            else setOf("version", "outgoing", "operations"))
        val records = value.getJSONArray("outgoing")
        val identities = mutableSetOf<Pair<String, String>>()
        List(records.length()) { index ->
            val record = records.getJSONObject(index)
            val required = setOf("id", "local_account", "peer_account", "peer_device", "source_uri", "flags", "state")
            val optional = setOf("offer", "provider_generation", "session_id", "session_closed", "previous_session_ids")
            val keys = record.keys().asSequence().toSet()
            require(keys.containsAll(required) && keys.all { it in required || it in optional })
            val id = record.transferString("id")
            require(Regex("[0-9a-f]{32}").matches(id))
            listOf("local_account", "peer_account", "peer_device").forEach {
                require(Regex("[0-9a-f]{64}").matches(record.transferString(it)))
            }
            require(identities.add(record.transferString("local_account") to id))
            require(record.transferString("source_uri").let { it.startsWith("content://") && it.length <= 8192 })
            require(record.transferLong("flags") <= Int.MAX_VALUE)
            val state = record.transferString("state")
            require(state in setOf("preparing", "prepared", "opening", "offered", "completed", "cancelled", "interrupted", "declined"))
            if (record.has("offer")) require(TransferOffer.fromJson(record.getJSONObject("offer")).id == id)
            if (state in setOf("prepared", "opening", "offered", "completed", "declined")) require(record.has("offer"))
            if (record.has("provider_generation")) require(record.transferString("provider_generation").let { it.isNotBlank() && it.length <= 256 })
            if (record.has("session_id")) require(record.transferString("session_id").let { it.isNotBlank() && it.length <= 256 })
            if (record.has("previous_session_ids")) {
                val previous = record.getJSONArray("previous_session_ids")
                require(previous.length() <= 128)
                val seen = mutableSetOf<String>()
                for (index in 0 until previous.length()) {
                    val session = previous.get(index)
                    require(session is String && session.isNotBlank() && session.length <= 256 && seen.add(session))
                }
                if (record.has("session_id")) require(record.transferString("session_id") !in seen)
            }
            if (state in setOf("opening", "offered")) require(record.has("provider_generation"))
            if (state == "offered") require(record.has("session_id"))
            if (record.has("session_closed")) require(record.get("session_closed") is Boolean)
            record
        }
        if (version == 1L) value.put("version", 2).put("operations", JSONArray())
        TransferSessionOperations.validateLedgers(value)
        return value
    }
    private fun readJson(reader: JsonReader, depth: Int): Any {
        require(depth <= 8) { "Transfer history nesting exceeds its bound" }
        return when (reader.peek()) {
            JsonToken.BEGIN_OBJECT -> {
                val value = JSONObject()
                val seen = mutableSetOf<String>()
                reader.beginObject()
                while (reader.hasNext()) {
                    val key = reader.nextName()
                    require(seen.add(key)) { "Duplicate transfer history field" }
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
                it.toLongOrNull() ?: error("Transfer history integer exceeds its bound")
            }
            JsonToken.BOOLEAN -> reader.nextBoolean()
            else -> error("Invalid transfer history value")
        }
    }
}
