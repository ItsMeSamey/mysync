package com.smallthingz.centeral.livefolder

import android.content.Context
import android.os.Looper
import android.system.Os
import com.smallthingz.centeral.transfer.transferPrivateRoot
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import java.io.File
import java.nio.channels.FileChannel
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.BasicFileAttributes
import java.security.MessageDigest
import java.util.UUID
import org.json.JSONObject

internal data class SafUploadSessionOperation(val namespace: String, val sequence: Long) {
    init { require(namespace.matches(Regex("[0-9a-f]{32}")) && sequence > 0) }
}
internal data class SafUploadAllocatorInventory(val status: SafUploadInventoryStatus,
    val unresolvedPrincipals: List<String> = emptyList(), val unknownRecords: Int = 0) {
    val admissionBlocked get() = status != SafUploadInventoryStatus.Observed || unresolvedPrincipals.isNotEmpty() || unknownRecords != 0
}

/** One durable namespace per account/device/app; no generation or transient owner nonce rotation.
 * A sequence escapes only after its advance is synced. Partial state is retained, never reset. */
internal object SafUploadSessionAllocator {
    const val ROOT = "shared-folders-upload-session-sequences-v1"
    private val monitor = Any()
    private val poisoned = mutableSetOf<String>()
    private fun offMain() = check(Looper.myLooper() != Looper.getMainLooper())
    private fun principal(owner: SafExportOwner) = JSONObject().put("account", owner.account).put("device", owner.device).put("app", owner.app)
    private fun key(principal: JSONObject): String {
        principal.exact("account", "device", "app")
        val account = principal.text("account"); val device = principal.text("device"); val app = principal.text("app")
        require(copyHash(account) && copyHash(device) && app == SHARED_FOLDERS_APP)
        // Fixed order and lengths, independent of JSONObject map ordering.
        return MessageDigest.getInstance("SHA-256").digest((account + device + app).toByteArray(Charsets.UTF_8))
            .joinToString("") { "%02x".format(it.toInt() and 255) }
    }
    private fun attributes(file: File) = Files.readAttributes(file.toPath(), BasicFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS)
    private fun absent(file: File): Boolean = try { attributes(file); false } catch (_: NoSuchFileException) { true }
    private fun read(file: File): JSONObject {
        val before = attributes(file)
        require(before.isRegularFile && !before.isSymbolicLink && before.size() in 1..4096)
        val bytes = Files.newInputStream(file.toPath(), StandardOpenOption.READ, LinkOption.NOFOLLOW_LINKS).use { input ->
            val out = java.io.ByteArrayOutputStream(); val buffer = ByteArray(1024)
            while (true) { val count = input.read(buffer); if (count < 0) break
                check(count > 0 && out.size() + count <= 4096); out.write(buffer, 0, count) }
            out.toByteArray()
        }
        val after = attributes(file)
        check(before.fileKey() == after.fileKey() && before.lastModifiedTime() == after.lastModifiedTime() &&
            before.size() == bytes.size.toLong() && after.size() == before.size())
        return JSONObject(bytes.toString(Charsets.UTF_8))
    }
    private fun validate(id: String, record: JSONObject): SafUploadSessionOperation {
        record.exact("version", "principal", "namespace", "last_sequence")
        require(record.integer("version") == 1L && key(record.getJSONObject("principal")) == id)
        return SafUploadSessionOperation(record.text("namespace"), record.integer("last_sequence"))
    }
    private fun exclusiveWrite(file: File, bytes: ByteArray) {
        FileChannel.open(file.toPath(), StandardOpenOption.CREATE_NEW, StandardOpenOption.WRITE, LinkOption.NOFOLLOW_LINKS).use { channel ->
            val buffer = java.nio.ByteBuffer.wrap(bytes)
            while (buffer.hasRemaining()) check(channel.write(buffer) > 0)
            channel.force(true)
        }
    }

    fun allocate(context: Context, owner: SafExportOwner): SafUploadSessionOperation {
        offMain(); require(owner.app == SHARED_FOLDERS_APP)
        synchronized(monitor) {
            val principal = principal(owner); val id = key(principal)
            val root = File(transferPrivateRoot(context), ROOT)
            if (absent(root)) { Files.createDirectory(root.toPath()); syncPrivateDirectory(root.parentFile!!) }
            val rootAttributes = attributes(root); check(rootAttributes.isDirectory && !rootAttributes.isSymbolicLink)
            val directory = File(root, id); val fresh = absent(directory)
            if (fresh) { Files.createDirectory(directory.toPath()); syncPrivateDirectory(root) }
            val info = attributes(directory); check(info.isDirectory && !info.isSymbolicLink)
            val poisonKey = directory.absolutePath
            check(poisonKey !in poisoned)
            val lock = File(directory, "allocator.lock")
            check(absent(lock) || attributes(lock).let { it.isRegularFile && !it.isSymbolicLink })
            FileChannel.open(lock.toPath(), StandardOpenOption.CREATE, StandardOpenOption.WRITE, LinkOption.NOFOLLOW_LINKS).use { channel ->
                channel.tryLock().use { held ->
                    checkNotNull(held) { "Original allocation is already owned" }
                    val pending = File(directory, "allocation.pending")
                    val next = File(directory, "receipt.next")
                    val receipt = File(directory, "receipt.json")
                    check(absent(pending) && absent(next)) { "Original allocation remains uncertain" }
                    val old = if (fresh) { check(absent(receipt)); null } else validate(id, read(receipt))
                    val operation = SafUploadSessionOperation(old?.namespace ?: UUID.randomUUID().toString().replace("-", ""),
                        Math.addExact(old?.sequence ?: 0L, 1L))
                    val record = JSONObject().put("version", 1).put("principal", principal)
                        .put("namespace", operation.namespace).put("last_sequence", operation.sequence)
                    // Poison before the first durable intent attempt. No retry may turn a
                    // partial/failed allocation into permission to reuse or recreate a sequence.
                    poisoned += poisonKey
                    exclusiveWrite(pending, record.toString().toByteArray(Charsets.UTF_8)); syncPrivateDirectory(directory)
                    exclusiveWrite(next, record.toString().toByteArray(Charsets.UTF_8))
                    Os.rename(next.path, receipt.path); syncPrivateDirectory(directory)
                    Files.delete(pending.toPath()); syncPrivateDirectory(directory)
                    poisoned -= poisonKey
                    return operation
                }
            }
        }
    }

    /** Read-only startup observation. Does not create locks, allocate or repair a ledger. */
    fun inventory(context: Context): SafUploadAllocatorInventory {
        offMain()
        synchronized(monitor) {
            val debts = mutableListOf<String>(); var unknown = 0
            try {
                val root = File(transferPrivateRoot(context), ROOT)
                if (absent(root)) return SafUploadAllocatorInventory(SafUploadInventoryStatus.Observed)
                val info = attributes(root); check(info.isDirectory && !info.isSymbolicLink)
                Files.newDirectoryStream(root.toPath()).use { entries ->
                    var count = 0
                    for (path in entries) {
                        if (++count > 4096) { unknown++; break }
                        val id = path.fileName.toString()
                        try {
                            require(id.matches(Regex("[0-9a-f]{64}")))
                            val directory = path.toFile(); val shape = attributes(directory)
                            check(shape.isDirectory && !shape.isSymbolicLink && directory.absolutePath !in poisoned)
                            check(absent(File(directory, "allocation.pending")) && absent(File(directory, "receipt.next")))
                            validate(id, read(File(directory, "receipt.json")))
                        } catch (_: Exception) { if (id.matches(Regex("[0-9a-f]{64}"))) debts += id else unknown++ }
                    }
                }
                return SafUploadAllocatorInventory(SafUploadInventoryStatus.Observed, debts, unknown)
            } catch (_: Exception) { return SafUploadAllocatorInventory(SafUploadInventoryStatus.Failed, debts, unknown + 1) }
        }
    }
}
