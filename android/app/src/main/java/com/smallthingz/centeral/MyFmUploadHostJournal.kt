package com.smallthingz.centeral

import android.content.Context
import android.os.Looper
import android.os.UserManager
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructStat
import android.util.Base64
import com.smallthingz.centeral.transfer.PRIVATE_OPEN_CLOEXEC
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import com.smallthingz.centeral.transfer.transferPrivateRoot
import org.json.JSONObject
import java.io.Closeable
import java.io.DataInputStream
import java.io.EOFException
import java.io.File
import java.io.FileDescriptor
import java.io.FileInputStream
import java.io.FileOutputStream
import java.nio.ByteBuffer
import java.nio.channels.FileLock
import java.security.MessageDigest

/** Exact immutable original native-reviewed opening facts. The original Binder
 * anchor remains in memory; cold observations never recreate that anchor. */
internal class MyFmUploadJournalHeader(
    val attempt: String,
    val grant: String,
    val binding: MyFmUploadBinding,
    exactBindingBytes: ByteArray,
    val androidOwner: LocalProviderOwner,
    val accountGeneration: Long,
    val fgsOwnerNonce: String,
    val endpoint: MyFmUploadEndpointIdentity,
) {
    private val bindingBytes = exactBindingBytes.copyOf()
    internal fun originalBindingForTransport(): ByteArray = bindingBytes.copyOf()
    init {
        require(listOf(attempt, grant, fgsOwnerNonce).all { localPermissionHex(it, 64) })
        require(attempt != grant && attempt != binding.rootIdentity && grant != binding.rootIdentity)
        require(MyFmUploadWire.binding(bindingBytes) == binding)
        require(binding.approval.account == androidOwner.accountId && accountGeneration > 0)
        require(endpoint.principal.packageName == MYFM_UPLOAD_PACKAGE && endpoint.principal.uid > 0 &&
            endpoint.principal.signerSha256 == setOf(MYFM_UPLOAD_SIGNER_SHA256))
    }

    /** Includes only opaque private capability/route facts, never a local
     * filesystem root, command payload, credential, or Binder object. */
    internal fun encode(): ByteArray = JSONObject()
        .put("format", "centeral.myfm-upload-host.v1")
        .put("attempt", attempt).put("grant", grant)
        .put("root_identity", binding.rootIdentity)
        .put("service_instance", binding.provider)
        .put("android_provider_generation", androidOwner.providerGeneration)
        .put("account", androidOwner.accountId)
        .put("account_generation", accountGeneration)
        .put("fgs_owner_nonce", fgsOwnerNonce)
        .put("package", endpoint.principal.packageName).put("uid", endpoint.principal.uid)
        .put("signer", MYFM_UPLOAD_SIGNER_SHA256).put("install_epoch", endpoint.installEpoch)
        .put("binding", Base64.encodeToString(bindingBytes, Base64.NO_WRAP))
        .toString().encodeToByteArray()
}

internal enum class MyFmUploadJournalKind(val wire: Int) {
    OpenPending(1), OpenJoined(2), WorkPending(3), WorkJoined(4), RetirementObserved(5), OpenNotAdmitted(6),
}

/** Opaque result of a real append+force. Only a journal's retained original
 * object identity may satisfy requireLatest; the native adapter must also
 * verify the exact app-private persisted record before constructing its
 * independent private durable proof. */
internal interface MyFmUploadDurableReceipt {
    val attempt: String
    val sequence: Long
    val kind: MyFmUploadJournalKind
    val sha256: String
}

/** Exact old immutable facts, cleanup-only; no reconstructed live owner,
 * Binder anchor or automatically re-opened root. Ordinary class avoids a
 * generated toString that could expose the private opaque grant. */
internal class MyFmUploadColdOriginal internal constructor(
    val attempt: String, val grant: String, val binding: MyFmUploadBinding,
    private val bindingBytes: ByteArray, val androidOwner: LocalProviderOwner,
    val accountGeneration: Long, val fgsOwnerNonce: String,
    val uid: Int, val installEpoch: String,
) {
    fun originalBindingForCleanup(): ByteArray = bindingBytes.copyOf()
}

internal class MyFmUploadColdObservation(
    val attempt: String,
    val observedRecords: Long,
    val lastKind: MyFmUploadJournalKind?,
    val lastSha256: String?,
    val uncertain: Boolean,
    val original: MyFmUploadColdOriginal?,
    private val observedRetirementBytes: ByteArray?,
) {
    fun originalRetirementForCleanup(): ByteArray? = observedRetirementBytes?.copyOf()
}

/** Separate app-private host journal, not the READ-only SAF export or outbound
 * upload requester. Append compact per-effect metadata and SHA-256 only. A
 * torn/unknown write permanently poisons this live owner; no truncation,
 * replay, or guessed successful retirement. */
internal class MyFmUploadHostJournal private constructor(
    val header: MyFmUploadJournalHeader,
    private val directory: File,
    private val file: File,
    private val stream: FileOutputStream,
    private val lock: FileLock,
    private val directoryIdentity: StructStat,
    private val fileIdentity: StructStat,
) : Closeable {
    private class Receipt(
        override val attempt: String, override val sequence: Long,
        override val kind: MyFmUploadJournalKind, override val sha256: String,
    ) : MyFmUploadDurableReceipt

    private sealed interface Phase {
        data object Prepared : Phase
        data object OpenNotAdmitted : Phase
        data class Open(val lease: String, val lastRequest: Long = 0, val lastSequence: Long = 0,
            val previousOutputProof: String? = null) : Phase
        data class WorkPending(val open: Open, val request: Long, val sequence: Long) : Phase
        data class WorkJoined(val open: Open, val request: Long, val sequence: Long) : Phase
        data class RetirementObserved(val lease: String, val receiptDigest: String) : Phase
    }
    private var phase: Phase = Phase.Prepared
    private var uncertain = false
    private var closed = false
    private var size = 0L
    private var sequence = 0L
    private var chain = ByteArray(32)
    private var latest: Receipt? = null

    private fun requireOffMain() { check(Looper.myLooper() != Looper.getMainLooper()) }
    private fun requireHealthy() {
        requireOffMain()
        check(!uncertain && !closed && lock.isValid)
        val dir = ownedDirectory(directory)
        val descriptor = Os.fstat(stream.fd)
        val path = Os.lstat(file.path)
        check(sameNode(dir, directoryIdentity) && sameNode(descriptor, fileIdentity) &&
            sameNode(path, descriptor) && OsConstants.S_ISREG(descriptor.st_mode) &&
            descriptor.st_uid == Os.getuid() && descriptor.st_nlink == 1L &&
            descriptor.st_mode and 0x3f == 0 &&
            descriptor.st_size == size && path.st_size == size)
    }

    /** First durable header additionally publishes the new directory entry.
     * Subsequent append-only frames force file data and metadata, without
     * redundant directory sync or rewriting older records. */
    private fun append(kind: MyFmUploadJournalKind, payload: ByteArray, first: Boolean = false): Receipt {
        requireHealthy()
        require(payload.size in 1..MAX_FRAME - 1)
        check(sequence < Long.MAX_VALUE)
        val seq = sequence + 1
        val data = byteArrayOf(kind.wire.toByte()) + payload
        val prefix = ByteBuffer.allocate(12).putInt(data.size).putLong(seq).array()
        val next = hash(chain, prefix, data)
        val frameBytes = prefix.size + data.size + next.size
        check(size <= MAX_BYTES - frameBytes - if (first) MAGIC.size else 0)
        uncertain = true
        if (first) stream.write(MAGIC)
        stream.write(prefix)
        stream.write(data)
        stream.write(next)
        stream.channel.force(true)
        if (first) syncPrivateDirectory(directory)
        val newSize = size + frameBytes + if (first) MAGIC.size else 0
        val after = Os.fstat(stream.fd)
        check(sameNode(after, fileIdentity) && sameNode(Os.lstat(file.path), after) &&
            sameNode(ownedDirectory(directory), directoryIdentity) && after.st_size == newSize)
        size = newSize
        sequence = seq
        chain = next
        uncertain = false
        return Receipt(header.attempt, seq, kind, hex(next)).also { latest = it }
    }

    @Synchronized fun initialReceipt(): MyFmUploadDurableReceipt {
        requireHealthy()
        check(sequence == 1L && phase == Phase.Prepared && latest?.kind == MyFmUploadJournalKind.OpenPending)
        return checkNotNull(latest)
    }

    @Synchronized fun requireLatest(receipt: MyFmUploadDurableReceipt, kind: MyFmUploadJournalKind) {
        requireHealthy()
        check(latest === receipt && receipt.kind == kind && receipt.attempt == header.attempt &&
            receipt.sequence == sequence && receipt.sha256 == hex(chain))
    }

    /** Call only after native has retained the actual original joined open
     * result. A failure here cannot discard that native lease debt. */
    @Synchronized fun recordJoinedOpen(lease: String, actualReplyDigest: String): MyFmUploadDurableReceipt {
        check(phase == Phase.Prepared)
        require(lease != header.grant && lease != header.attempt && lease != header.binding.rootIdentity)
        val proof = append(MyFmUploadJournalKind.OpenJoined, binaryHex(lease) + binaryHex(actualReplyDigest))
        phase = Phase.Open(lease)
        return proof
    }

    /** Actual native one-use request ID is distinct from local Binder
     * sequence. Hash the exact typed command and raw chunk; never retain them.
     * The prior native output proof is attached to the next pending frame,
     * avoiding a redundant durable write between completed operations. */
    @Synchronized fun reserveWork(requestId: Long, brokerSequence: Long, command: ByteArray,
        chunk: ByteArray?): MyFmUploadDurableReceipt {
        val open = phase as? Phase.Open ?: error("Original upload owner has pending work")
        require(requestId > open.lastRequest && brokerSequence == open.lastSequence + 1 && brokerSequence > 0)
        require(command.size in 1..8192 && (chunk == null || chunk.size in 1..header.binding.approval.profile.maxChunkBytes))
        val fingerprint = MyFmUploadWire.fingerprint(requestId, command, chunk)
        val bytes = ByteBuffer.allocate(8 + 8 + 32 + 4 + 32 + 32 + 32)
            .putLong(requestId).putLong(brokerSequence).put(hash(command)).putInt(chunk?.size ?: 0)
            .put(chunk?.let { hash(it) } ?: ByteArray(32))
            .put(open.previousOutputProof?.let(::binaryHex) ?: ByteArray(32))
            .put(binaryHex(fingerprint)).array()
        val proof = append(MyFmUploadJournalKind.WorkPending, bytes)
        phase = Phase.WorkPending(open, requestId, brokerSequence)
        return proof
    }

    /** Native retains actual response before this journal call. Both the
     * observed raw reply hash and normalized SDK Response.encode_for(profile)
     * hash are bound to exact original request ID/sequence. */
    @Synchronized fun recordJoinedWork(requestId: Long, brokerSequence: Long,
        rawReply: ByteArray, normalizedReplyDigest: String): MyFmUploadDurableReceipt {
        val pending = phase as? Phase.WorkPending ?: error("Original upload work absent")
        check(pending.request == requestId && pending.sequence == brokerSequence)
        require(rawReply.size in 1..65536)
        val bytes = ByteBuffer.allocate(8 + 8 + 32 + 32).putLong(requestId).putLong(brokerSequence)
            .put(hash(rawReply)).put(binaryHex(normalizedReplyDigest)).array()
        val proof = append(MyFmUploadJournalKind.WorkJoined, bytes)
        phase = Phase.WorkJoined(pending.open, requestId, brokerSequence)
        return proof
    }

    /** Only the eventual native adapter's exact original output/join evidence
     * may call this. There is no extra fsync: the next pending frame records
     * that proof; cold recovery never interprets this local state as replay. */
    @Synchronized fun retainNativeOutputJoined(requestId: Long, brokerSequence: Long,
        actualOutputDigest: String) {
        requireHealthy()
        val joined = phase as? Phase.WorkJoined ?: error("Original joined reply absent")
        check(joined.request == requestId && joined.sequence == brokerSequence)
        binaryHex(actualOutputDigest)
        phase = joined.open.copy(lastRequest = requestId, lastSequence = brokerSequence,
            previousOutputProof = actualOutputDigest)
    }

    /** Record the exact observed retirement reply for later native review and
     * close_ack. Recording it is not proof of worker/stage/durable settlement;
     * no removal or successful-close method exists in this preliminary owner. */
    @Synchronized fun recordObservedRetirement(exactReceipt: ByteArray): MyFmUploadDurableReceipt {
        check(phase != Phase.OpenNotAdmitted)
        val receipt = MyFmUploadWire.retirement(exactReceipt)
        check(receipt.attempt == header.attempt && receipt.grant == header.grant && receipt.binding == header.binding)
        val expectedLease = when (val current = phase) {
            is Phase.Open -> current.lease
            is Phase.WorkPending -> current.open.lease
            is Phase.WorkJoined -> current.open.lease
            is Phase.RetirementObserved -> current.lease
            else -> null
        }
        check(expectedLease == null || expectedLease == receipt.lease)
        val receiptDigest = hex(hash(exactReceipt))
        val previous = phase as? Phase.RetirementObserved
        if (previous?.receiptDigest == receiptDigest) {
            // Original retirement polling can repeat an already durable
            // observation; no additional write or inference of settlement.
            requireHealthy()
            return checkNotNull(latest)
        }
        val proof = append(MyFmUploadJournalKind.RetirementObserved, exactReceipt.copyOf())
        phase = Phase.RetirementObserved(receipt.lease, receiptDigest)
        return proof
    }

    /** Actual same-original live NotAdmitted response, observed before ACK.
     * A cold reader can see the durable fact, never infer a successful ACK. */
    @Synchronized fun recordObservedNotAdmitted(exactPayload:ByteArray):MyFmUploadDurableReceipt {
        requireHealthy()
        val expected=MyFmUploadBrokerWire.notAdmittedPayload(header.grant,header.attempt,
            header.originalBindingForTransport())
        check(exactPayload.contentEquals(expected))
        if(phase==Phase.OpenNotAdmitted)return checkNotNull(latest)
        check(phase==Phase.Prepared && sequence==1L && latest?.kind==MyFmUploadJournalKind.OpenPending)
        val proof=append(MyFmUploadJournalKind.OpenNotAdmitted,exactPayload)
        phase=Phase.OpenNotAdmitted
        return proof
    }

    @Synchronized override fun close() {
        if (closed) return
        closed = true
        try { lock.release() } finally { closeDescriptor(stream, stream.fd) }
        // Closing a local descriptor does not settle the original broker/native
        // owner. Keep every journal entry for explicit cleanup-only recovery.
    }

    companion object {
        internal const val ROOT = "linked-upload-host-v1"
        internal const val FILE = "receipt.frames"
        private val MAGIC = "CUHJ1\u0000".encodeToByteArray()
        private const val MAX_FRAME = 16384
        private const val MAX_BYTES = 32L * 1024L * 1024L

        private fun hash(vararg bytes: ByteArray): ByteArray = MessageDigest.getInstance("SHA-256").run {
            bytes.forEach(::update)
            digest()
        }
        private fun hex(bytes: ByteArray) = bytes.joinToString("") { (it.toInt() and 255).toString(16).padStart(2, '0') }
        private fun binaryHex(value: String): ByteArray {
            require(localPermissionHex(value, 64))
            return ByteArray(32) { index -> value.substring(index * 2, index * 2 + 2).toInt(16).toByte() }
        }
        private fun closeDescriptor(stream: Closeable, fd: FileDescriptor) {
            try { stream.close() } finally { if (fd.valid()) Os.close(fd) }
        }
        private fun sameNode(a: StructStat, b: StructStat) = a.st_dev == b.st_dev && a.st_ino == b.st_ino
        private fun ownedDirectory(file: File): StructStat = Os.lstat(file.path).also {
            check(OsConstants.S_ISDIR(it.st_mode) && it.st_uid == Os.getuid() &&
                it.st_mode and 0x3f == 0 && file.canonicalFile == file.absoluteFile)
        }
        private fun privateRoot(context: Context): File {
            check(Looper.myLooper() != Looper.getMainLooper())
            check(!context.isDeviceProtectedStorage &&
                context.getSystemService(UserManager::class.java)?.isUserUnlocked == true)
            return transferPrivateRoot(context)
        }

        fun create(context: Context, header: MyFmUploadJournalHeader): MyFmUploadHostJournal {
            val parent = privateRoot(context)
            val root = File(parent, ROOT)
            val rootCreated = try {
                Os.mkdir(root.path, 0x1c0) // 0700
                true
            } catch (exists: ErrnoException) {
                if (exists.errno != OsConstants.EEXIST) throw exists
                false
            }
            if (rootCreated) syncPrivateDirectory(parent)
            ownedDirectory(root)
            val directory = File(root, header.attempt)
            // Exact original attempt is never reopened or overwritten.
            Os.mkdir(directory.path, 0x1c0)
            syncPrivateDirectory(root)
            val dir = ownedDirectory(directory)
            val file = File(directory, FILE)
            val fd = Os.open(file.path, OsConstants.O_WRONLY or OsConstants.O_CREAT or OsConstants.O_EXCL or
                OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0x180) // 0600
            var stream: FileOutputStream? = null
            try {
                val node = Os.fstat(fd)
                check(OsConstants.S_ISREG(node.st_mode) && node.st_uid == Os.getuid() &&
                    node.st_nlink == 1L && node.st_mode and 0x3f == 0 &&
                    node.st_size == 0L && sameNode(node, Os.lstat(file.path)))
                stream = FileOutputStream(fd)
                val fileLock = checkNotNull(stream.channel.tryLock())
                val journal = MyFmUploadHostJournal(header, directory, file, stream, fileLock, dir, node)
                journal.append(MyFmUploadJournalKind.OpenPending, header.encode(), first = true)
                return journal
            } catch (failure: Throwable) {
                if (stream != null) runCatching { closeDescriptor(stream, fd) } else runCatching { Os.close(fd) }
                // Preserve partially-created directory/file as explicit debt.
                throw failure
            }
        }

        private fun decodeOriginal(attempt: String, payload: ByteArray): MyFmUploadColdOriginal {
            val value = JSONObject(payload.decodeToString(throwOnInvalidSequence = true))
            check(value.keys().asSequence().toSet() == setOf("format", "attempt", "grant", "root_identity",
                "service_instance", "android_provider_generation", "account", "account_generation",
                "fgs_owner_nonce", "package", "uid", "signer", "install_epoch", "binding"))
            fun text(key: String) = value.get(key) as? String ?: error("Invalid original private journal receipt")
            fun number(key: String): Long {
                val n = value.get(key)
                return when (n) { is Int -> n.toLong(); is Long -> n; else -> error("Invalid original journal number") }
            }
            val grant = text("grant"); val fgs = text("fgs_owner_nonce"); val install = text("install_epoch")
            val encoded = text("binding")
            val raw = Base64.decode(encoded, Base64.NO_WRAP)
            check(Base64.encodeToString(raw, Base64.NO_WRAP) == encoded)
            val binding = MyFmUploadWire.binding(raw)
            val owner = LocalProviderOwner(text("account"), text("android_provider_generation"))
            val generation = number("account_generation"); val uid = number("uid")
            check(text("format") == "centeral.myfm-upload-host.v1" && text("attempt") == attempt &&
                listOf(grant, fgs, install).all { localPermissionHex(it, 64) } && attempt != grant &&
                binding.rootIdentity != grant && binding.rootIdentity != attempt && text("root_identity") == binding.rootIdentity &&
                text("service_instance") == binding.provider && owner.accountId == binding.approval.account &&
                generation > 0 && uid in 1..Int.MAX_VALUE.toLong() &&
                text("package") == MYFM_UPLOAD_PACKAGE && text("signer") == MYFM_UPLOAD_SIGNER_SHA256)
            return MyFmUploadColdOriginal(attempt, grant, binding, raw, owner, generation, fgs, uid.toInt(), install)
        }

        /** Read-only cold inventory. A valid hash-chain prefix is merely an
         * observation, not original Binder death, admission denial or settlement.
         * A torn suffix is reported as uncertain and never truncated. */
        fun inspect(context: Context, attempt: String): MyFmUploadColdObservation {
            require(localPermissionHex(attempt, 64))
            val parent = privateRoot(context)
            var seq = 0L
            var last: MyFmUploadJournalKind? = null
            var chain = ByteArray(32)
            var complete = false
            var original: MyFmUploadColdOriginal? = null
            var retirement: ByteArray? = null
            var originalLease: String? = null
            try {
                val root = File(parent, ROOT)
                ownedDirectory(root)
                val directory = File(root, attempt)
                val dir = ownedDirectory(directory)
                val file = File(directory, FILE)
                val fd = Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or
                    OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC, 0)
                val source = FileInputStream(fd)
                try {
                    val node = Os.fstat(fd)
                    check(OsConstants.S_ISREG(node.st_mode) && node.st_uid == Os.getuid() &&
                        node.st_nlink == 1L && node.st_size in 1..MAX_BYTES &&
                        sameNode(node, Os.lstat(file.path)))
                    val input = DataInputStream(source)
                    val magic = ByteArray(MAGIC.size)
                    input.readFully(magic)
                    check(magic.contentEquals(MAGIC))
                    var readBytes = MAGIC.size.toLong()
                    while (true) {
                        val first = input.read()
                        if (first < 0) { complete = true; break }
                        val prefix = ByteArray(12)
                        prefix[0] = first.toByte()
                        input.readFully(prefix, 1, 11)
                        val header = ByteBuffer.wrap(prefix)
                        val len = header.int; val next = header.long
                        check(len in 2..MAX_FRAME && next == seq + 1)
                        readBytes += 12L + len + 32
                        check(readBytes <= MAX_BYTES)
                        val data = ByteArray(len); input.readFully(data)
                        val digest = ByteArray(32); input.readFully(digest)
                        check(hash(chain, prefix, data).contentEquals(digest))
                        val kind = MyFmUploadJournalKind.entries.singleOrNull { it.wire == data[0].toInt() }
                            ?: error("Unknown original journal frame")
                        check((seq == 0L) == (kind == MyFmUploadJournalKind.OpenPending))
                        if (seq == 0L) original = decodeOriginal(attempt, data.copyOfRange(1, data.size))
                        check(last != MyFmUploadJournalKind.OpenNotAdmitted)
                        if (kind == MyFmUploadJournalKind.OpenNotAdmitted) {
                            val owner=checkNotNull(original)
                            check(seq==1L && last==MyFmUploadJournalKind.OpenPending && originalLease==null &&
                                data.size==97 && data.copyOfRange(1,data.size).contentEquals(
                                    MyFmUploadBrokerWire.notAdmittedPayload(owner.grant,owner.attempt,
                                        owner.originalBindingForCleanup())))
                        }
                        if (kind == MyFmUploadJournalKind.OpenJoined) {
                            check(originalLease == null && data.size == 65)
                            originalLease = hex(data.copyOfRange(1, 33))
                        }
                        if (kind == MyFmUploadJournalKind.RetirementObserved) {
                            val raw = data.copyOfRange(1, data.size)
                            val receipt = MyFmUploadWire.retirement(raw)
                            val owner = checkNotNull(original)
                            check(receipt.attempt == owner.attempt && receipt.grant == owner.grant &&
                                receipt.binding == owner.binding && (originalLease == null || originalLease == receipt.lease))
                            originalLease = receipt.lease
                            retirement = raw
                        }
                        chain = digest; last = kind; seq = next
                    }
                    val after = Os.fstat(fd)
                    check(sameNode(after, node) && sameNode(Os.lstat(file.path), node) &&
                        sameNode(ownedDirectory(directory), dir) && after.st_size == readBytes && seq > 0L)
                } finally { closeDescriptor(source, fd) }
            } catch (cancelled: java.util.concurrent.CancellationException) {
                throw cancelled
            } catch (_: EOFException) {
                complete = false
            } catch (_: Exception) {
                complete = false
            }
            return MyFmUploadColdObservation(attempt, seq, last, if (seq > 0) hex(chain) else null,
                !complete, original, retirement)
        }
    }
}
