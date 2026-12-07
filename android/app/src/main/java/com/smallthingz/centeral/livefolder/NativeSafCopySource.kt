package com.smallthingz.centeral.livefolder

import android.os.CancellationSignal
import java.util.concurrent.CancellationException
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONArray
import org.json.JSONObject

/** Test port mirrors the concrete facade only; production construction always delegates below.
 * Test responses do not establish JNI, framing, peer authentication, or native task qualification. */
internal interface NativeSafCopyPort {
    val owner: SafExportOwner
    fun context(): FolderRequesterContext
    fun request(operation: JSONObject, signal: CancellationSignal, deadlineNanos: Long): FolderRequesterReply
    fun acknowledge(requestId: Long)
    fun stopAdmission()
    fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure
    fun requireOriginalClosure(proof: FolderRequesterClosure) { error("Original facade closure verification is unavailable") }
}

internal data class NativeSafCopyCleanup(
    val tokenReplyObserved: Boolean, val closeReplyConsumed: Boolean,
    val closure: FolderRequesterClosure?, val failureClass: String?,
) {
    val copyAndLocalOwnerSettled: Boolean get() = tokenReplyObserved && closeReplyConsumed &&
        closure?.nativeTaskJoined == true && closure.localSessionClosed && closure.durableOperationRetired && closure.journalSettled
}

/** One copy on one original concrete requester. No endpoint discovery, pairing, permission change,
 * implicit acknowledgment, read retry, or native owner replacement is performed here. */
internal class NativeSafCopySource internal constructor(
    override val binding: SafCopyBinding, private val port: NativeSafCopyPort,
) : SafCopySource {
    constructor(binding: SafCopyBinding, requester: NativeFolderRequester) : this(binding, object : NativeSafCopyPort {
        override val owner get() = requester.owner
        override fun context() = requester.context()
        override fun request(operation: JSONObject, signal: CancellationSignal, deadlineNanos: Long) =
            requester.request(operation, signal, deadlineNanos)
        override fun acknowledge(requestId: Long) = requester.acknowledge(requestId)
        override fun stopAdmission() = requester.stopAdmission()
        override fun closeAndSettle(deadlineNanos: Long) = requester.closeAndSettle(deadlineNanos)
        override fun requireOriginalClosure(proof: FolderRequesterClosure) = requester.requireOriginalClosure(proof)
    })

    private enum class ReceiptKind { Open, Read, Finish }
    private data class Pending(val requestId: Long, val kind: ReceiptKind, val nextOffset: Long)
    private val stopped = AtomicBoolean(false)
    private var poisoned = false
    private var openEntered = false
    private var opened: SafCopyOpened? = null
    private var offset = 0L
    private var finished = false
    private var lastRequest = 0L
    private var pending: Pending? = null
    private var acknowledgmentEntered = false
    private var cleanupEntered = false
    @Volatile var cleanupEvidence: NativeSafCopyCleanup? = null
        private set

    init { checkContext() }

    /** Local owner retirement is distinct from receipt of a CopyClosed reply. */
    fun retirementProof(closure: FolderRequesterClosure): RetirementProof = RetirementProof.verified(this, closure)

    class RetirementProof private constructor(private val original: NativeSafCopySource) {
        fun requireOriginal(source: SafCopySource, binding: SafCopyBinding) {
            check(source === original && original.binding == binding) { "Original copy retirement owner changed" }
        }
        companion object {
            internal fun verified(source: NativeSafCopySource, closure: FolderRequesterClosure): RetirementProof {
                source.checkContext()
                source.port.requireOriginalClosure(closure)
                check(closure.nativeTaskJoined && closure.localSessionClosed && closure.durableOperationRetired &&
                    closure.journalSettled && !closure.nativeOwnerAbsent)
                return RetirementProof(source)
            }
        }
    }

    private fun checkContext() {
        val actual = port.context()
        check(port.owner == binding.owner && actual.owner == binding.owner &&
            actual.peerAccount == binding.peerAccount && actual.peerDevice == binding.peerDevice &&
            actual.resource == binding.resource && actual.session == binding.session &&
            actual.exportId == binding.exportId && actual.exportRevision == binding.exportRevision) {
            "Original copy requester context changed"
        }
    }
    private fun checkAdmission(signal: CancellationSignal, deadlineNanos: Long) {
        check(!poisoned && !cleanupEntered) { "Copy requester requires original cleanup" }
        if (stopped.get() || Thread.currentThread().isInterrupted) throw CancellationException("Copy stopped")
        signal.throwIfCanceled()
        check(System.nanoTime() < deadlineNanos) { "Copy request deadline expired" }
        checkContext()
    }
    private fun poison(caught: Throwable): Nothing {
        poisoned = true
        if (stopped.compareAndSet(false, true)) {
            try { port.stopAdmission() } catch (stopFailure: Throwable) { caught.addSuppressed(stopFailure) }
        }
        throw caught
    }
    private fun request(operation: JSONObject, signal: CancellationSignal, deadlineNanos: Long): FolderRequesterReply {
        checkAdmission(signal, deadlineNanos)
        check(pending == null && !acknowledgmentEntered) { "Original output is not acknowledged" }
        val reply = port.request(operation, signal, deadlineNanos)
        checkAdmission(signal, deadlineNanos)
        check(reply.requestId > lastRequest && reply.results.isNotEmpty() && reply.results.size <= 33) {
            "Copy response receipt changed"
        }
        lastRequest = reply.requestId
        return reply
    }

    @Synchronized override fun open(signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyOpened> {
        try {
            check(!openEntered && opened == null) { "Original copy open was already entered" }
            openEntered = true
            val reply = request(JSONObject().put("kind", "open_copy").put("item", binding.item), signal, deadlineNanos)
            val result = single(reply, "copy_opened", "descriptor")
            val descriptor = (result.get("descriptor") as? JSONObject) ?: error("Invalid copy descriptor object")
            exact(descriptor, "token", "item", "version", "size")
            val value = SafCopyOpened(text(descriptor, "token"), text(descriptor, "item"),
                text(descriptor, "version"), count(descriptor, "size"))
            check(value.item == binding.item) { "Copy descriptor item changed" }
            opened = value
            pending = Pending(reply.requestId, ReceiptKind.Open, 0L)
            return SafCopyReply(reply.requestId, value)
        } catch (caught: Throwable) { poison(caught) }
    }

    @Synchronized override fun read(token: String, offset: Long, length: Int, signal: CancellationSignal,
        deadlineNanos: Long): SafCopyReply<SafCopyRange> {
        try {
            val original = checkNotNull(opened) { "Copy has no original descriptor" }
            check(token == original.token && !finished && offset == this.offset &&
                length in 1..SAF_COPY_READ_BYTES && offset <= original.size && length.toLong() <= original.size - offset) {
                "Copy range is outside original descriptor"
            }
            val reply = request(JSONObject().put("kind", "read_copy").put("token", token)
                .put("offset", offset).put("length", length), signal, deadlineNanos)
            val bytes = ByteArray(length)
            var used = 0
            reply.results.forEachIndexed { index, result ->
                rejectFailure(result)
                exact(result, "kind", "offset", "bytes", "eof")
                check(text(result, "kind") == "chunk") { "Unexpected copy range result" }
                check(used < length && count(result, "offset") == offset + used) { "Copy chunk offset changed" }
                val array = (result.get("bytes") as? JSONArray) ?: error("Invalid copy byte array")
                val eof = boolean(result, "eof")
                check(array.length() <= 8192 && (array.length() > 0 || eof) && array.length() <= length - used) {
                    "Copy chunk size differs"
                }
                for (i in 0 until array.length()) {
                    val value = array.get(i)
                    check(value is Int || value is Long) { "Copy byte is not an integer" }
                    val number = (value as Number).toLong()
                    check(number in 0..255) { "Copy byte is out of range" }
                    bytes[used + i] = number.toByte()
                }
                used += array.length()
                if (eof) check(index == reply.results.lastIndex && offset + used == original.size) { "Premature copy EOF" }
            }
            check(used == length) { "Copy response did not fill the original range" }
            pending = Pending(reply.requestId, ReceiptKind.Read, offset + length)
            return SafCopyReply(reply.requestId, SafCopyRange(offset, bytes))
        } catch (caught: Throwable) { poison(caught) }
    }

    @Synchronized override fun finish(token: String, signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyComplete> {
        try {
            val original = checkNotNull(opened) { "Copy has no original descriptor" }
            check(token == original.token && offset == original.size && !finished) { "Copy is not ready for original Finish" }
            val reply = request(JSONObject().put("kind", "finish_copy").put("token", token), signal, deadlineNanos)
            val envelope = single(reply, "copy_complete", "completion")
            val result = (envelope.get("completion") as? JSONObject) ?: error("Invalid copy completion object")
            exact(result, "token", "version", "size", "sha256", "eof")
            val value = SafCopyComplete(text(result, "token"), text(result, "version"), count(result, "size"),
                text(result, "sha256"), boolean(result, "eof"))
            check(value.matches(original)) { "Original copy completion changed" }
            pending = Pending(reply.requestId, ReceiptKind.Finish, offset)
            return SafCopyReply(reply.requestId, value)
        } catch (caught: Throwable) { poison(caught) }
    }

    @Synchronized override fun acknowledge(requestId: Long) {
        try {
            check(!stopped.get() && !poisoned && !cleanupEntered && !acknowledgmentEntered) { "Copy acknowledgment unavailable" }
            checkContext()
            val receipt = checkNotNull(pending) { "No original output is pending" }
            check(receipt.requestId == requestId) { "Wrong copy acknowledgment" }
            acknowledgmentEntered = true
            port.acknowledge(requestId)
            checkContext()
            if (stopped.get()) throw CancellationException("Copy stopped during acknowledgment")
            offset = receipt.nextOffset
            if (receipt.kind == ReceiptKind.Finish) finished = true
            pending = null
            acknowledgmentEntered = false
        } catch (caught: Throwable) { poison(caught) }
    }

    override fun cancel() {
        if (stopped.compareAndSet(false, true)) port.stopAdmission()
    }

    /** Once-only original-token attempt, followed by original native/session settlement even if
     * request admission is stopped. Cancellation/poison cannot bypass the SDK admission fence.
     * Every fact remains available separately when the conservative Boolean is false. */
    @Synchronized override fun closeCopy(token: String, deadlineNanos: Long): Boolean {
        val original = checkNotNull(opened) { "No original copy token was observed" }
        check(token == original.token) { "Cleanup token differs" }
        cleanupEvidence?.let { return it.copyAndLocalOwnerSettled }
        check(!cleanupEntered) { "Original cleanup outcome is unknown" }
        var tokenObserved = false
        var consumed = false
        var closure: FolderRequesterClosure? = null
        var problem: Throwable? = null
        // A cumulative acknowledgment of CloseCopy must not consume an unacknowledged Finish.
        val mayRequest = !stopped.get() && !poisoned && pending == null && !acknowledgmentEntered
        try {
            if (mayRequest) {
                val reply = request(JSONObject().put("kind", "close_copy").put("token", token),
                    CancellationSignal(), deadlineNanos)
                val result = single(reply, "copy_closed", "token")
                check(text(result, "token") == token) { "Cleanup response token differs" }
                tokenObserved = true
                // From here neither the close request nor its acknowledgment may be replayed.
                cleanupEntered = true
                checkContext()
                port.acknowledge(reply.requestId)
                consumed = true
            }
        } catch (caught: Throwable) { problem = caught }
        finally {
            cleanupEntered = true
            stopped.set(true)
            try { closure = port.closeAndSettle(deadlineNanos) }
            catch (caught: Throwable) { if (problem == null) problem = caught else problem.addSuppressed(caught) }
        }
        val evidence = NativeSafCopyCleanup(tokenObserved, consumed, closure, problem?.javaClass?.simpleName)
        cleanupEvidence = evidence
        return evidence.copyAndLocalOwnerSettled
    }

    private fun single(reply: FolderRequesterReply, kind: String, field: String): JSONObject {
        check(reply.results.size == 1) { "Unexpected copy response count" }
        val result = reply.results.single()
        rejectFailure(result)
        exact(result, "kind", field)
        check(text(result, "kind") == kind) { "Unexpected copy result kind" }
        return result
    }
    private fun rejectFailure(result: JSONObject) {
        if (result.opt("kind") == "failed") {
            exact(result, "kind", "code")
            val code = text(result, "code")
            check(code in setOf("unavailable", "permission_lost", "changed", "unsupported", "io", "cancelled")) {
                "Unknown copy failure code"
            }
            throw IllegalStateException("Live-folder source failure: $code")
        }
    }
    private fun exact(value: JSONObject, vararg names: String) {
        check(value.keys().asSequence().toSet() == names.toSet()) { "Copy result fields changed" }
    }
    private fun text(value: JSONObject, key: String) = (value.get(key) as? String) ?: error("Invalid copy string")
    private fun boolean(value: JSONObject, key: String) = (value.get(key) as? Boolean) ?: error("Invalid copy Boolean")
    private fun count(value: JSONObject, key: String): Long {
        val number = value.get(key)
        check(number is Int || number is Long) { "Invalid copy integer" }
        return (number as Number).toLong().also { check(it >= 0) { "Negative copy integer" } }
    }
}
