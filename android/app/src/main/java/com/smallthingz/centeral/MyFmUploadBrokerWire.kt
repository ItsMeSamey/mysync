package com.smallthingz.centeral

import android.os.Bundle
import android.os.IBinder

/** Exact dedicated local Binder contract. SDK request IDs remain distinct
 * from the local sequence; byte payloads are bounded and never logged. Actual
 * SDK Reply parsing and native route/effect authority belong to Rust. */
internal object MyFmUploadBrokerWire {
    const val MAX_REPLY_BYTES = 65536

    @Suppress("DEPRECATION")
    private inline fun <reified T> Bundle.exactValue(key: String): T =
        get(key) as? T ?: error("Invalid original typed folder reply")
    private fun Bundle.exact(vararg keys: String) = check(keySet() == keys.toSet())
    private fun token(value: String): String = value.also { require(localPermissionHex(it, 64)) }

    fun openExtras(grant: String, attempt: String, binding: ByteArray, owner: IBinder): Bundle =
        Bundle().apply {
            putString("grant", token(grant)); putString("attempt", token(attempt))
            val root = MyFmUploadWire.binding(binding).rootIdentity
            require(grant != attempt && grant != root && attempt != root)
            putByteArray("binding", binding.copyOf()); putBinder("owner", owner)
        }

    fun lease(reply: Bundle): String {
        reply.exact("lease")
        return token(reply.exactValue("lease"))
    }

    fun requestExtras(lease: String, binding: ByteArray, sequence: Long, requestId: Long,
        fingerprint: String, command: ByteArray, chunk: ByteArray?): Bundle {
        require(sequence > 0 && requestId > 0)
        val original = MyFmUploadWire.binding(binding)
        require(chunk == null || chunk.size in 1..original.approval.profile.maxChunkBytes)
        check(token(fingerprint) == MyFmUploadWire.fingerprint(requestId, command, chunk))
        return Bundle().apply {
            putString("lease", token(lease)); putByteArray("binding", binding.copyOf())
            putLong("sequence", sequence); putLong("request_id", requestId)
            putString("fingerprint", fingerprint); putByteArray("command", command.copyOf())
            if (chunk != null) putByteArray("chunk", chunk.copyOf())
        }
    }

    fun requestReply(reply: Bundle, lease: String, sequence: Long, requestId: Long,
        fingerprint: String): ByteArray {
        reply.exact("lease", "sequence", "request_id", "fingerprint", "reply")
        check(reply.exactValue<String>("lease") == lease && reply.exactValue<Long>("sequence") == sequence &&
            reply.exactValue<Long>("request_id") == requestId && reply.exactValue<String>("fingerprint") == fingerprint)
        return reply.exactValue<ByteArray>("reply").also { require(it.size in 1..MAX_REPLY_BYTES) }.copyOf()
    }

    fun closeExtras(lease: String, binding: ByteArray): Bundle = Bundle().apply {
        putString("lease", token(lease)); MyFmUploadWire.binding(binding)
        putByteArray("binding", binding.copyOf())
    }

    fun closeAckExtras(lease: String, grant: String, attempt: String, binding: ByteArray, receipt: ByteArray): Bundle =
        closeExtras(lease, binding).apply {
            putByteArray("receipt", checkedReceipt(receipt, grant, attempt, MyFmUploadWire.binding(binding), lease))
        }

    fun observedClose(reply: Bundle, grant: String, attempt: String, binding: MyFmUploadBinding,
        lease: String?): ByteArray {
        reply.exact("receipt")
        return checkedReceipt(reply.exactValue("receipt"), grant, attempt, binding, lease)
    }

    fun acknowledge(reply: Bundle) {
        reply.exact("acknowledged")
        check(reply.exactValue<Boolean>("acknowledged"))
    }

    fun abandonExtras(grant: String, attempt: String, binding: ByteArray, owner: IBinder): Bundle =
        openExtras(grant, attempt, binding, owner)

    fun coldExtras(grant: String, attempt: String, binding: ByteArray): Bundle =
        Bundle().apply {
            putString("grant", token(grant)); putString("attempt", token(attempt))
            val root = MyFmUploadWire.binding(binding).rootIdentity
            require(grant != attempt && grant != root && attempt != root)
            putByteArray("binding", binding.copyOf())
        }

    fun coldAckExtras(grant: String, attempt: String, binding: ByteArray, receipt: ByteArray): Bundle =
        coldExtras(grant, attempt, binding).apply {
            checkedReceipt(receipt, grant, attempt, MyFmUploadWire.binding(binding), null)
            putByteArray("receipt", receipt.copyOf())
        }

    sealed interface AbandonObservation {
        data object Pending : AbandonObservation
        data object Unobserved : AbandonObservation
        class NotAdmitted internal constructor(private val exactPayload:ByteArray):AbandonObservation {
            fun payloadForOriginalCleanup():ByteArray=exactPayload.copyOf()
        }
        class Retirement internal constructor(private val rawReceipt: ByteArray) : AbandonObservation {
            fun receiptForOriginalCleanup(): ByteArray = rawReceipt.copyOf()
        }
    }

    /** unobserved is deliberately not transformed into not_admitted; the cold
     * endpoint never authorizes a replacement anchor or mutation. */
    fun abandonObservation(reply: Bundle, grant: String, attempt: String, binding: MyFmUploadBinding,
        cold: Boolean, originalBindingBytes:ByteArray?=null): AbandonObservation {
        val state = reply.exactValue<String>("state")
        if (state == "retirement") reply.exact("grant", "attempt", "binding", "state", "receipt")
        else reply.exact("grant", "attempt", "binding", "state")
        check(reply.exactValue<String>("grant") == grant && reply.exactValue<String>("attempt") == attempt &&
            MyFmUploadWire.binding(reply.exactValue("binding")) == binding)
        return when (state) {
            "pending" -> AbandonObservation.Pending
            "unobserved" -> AbandonObservation.Unobserved
            "not_admitted" -> {
                check(!cold)
                val original=checkNotNull(originalBindingBytes)
                val actual=reply.exactValue<ByteArray>("binding")
                check(actual.contentEquals(original))
                AbandonObservation.NotAdmitted(notAdmittedPayload(grant,attempt,actual))
            }
            "retirement" -> AbandonObservation.Retirement(checkedReceipt(
                reply.exactValue("receipt"), grant, attempt, binding, null))
            else -> error("Invalid original typed folder observation")
        }
    }

    // CUHJ1 kind 6, exactly 96 bytes. The native verifier independently
    // reconstructs these bytes from the original retained grant, attempt and
    // binding. The serialized facts do not themselves authorize settlement.
    fun notAdmittedPayload(grant:String,attempt:String,binding:ByteArray):ByteArray {
        fun binary(value:String):ByteArray {
            token(value)
            return ByteArray(32){i->value.substring(i*2,i*2+2).toInt(16).toByte()}
        }
        val root=MyFmUploadWire.binding(binding).rootIdentity
        check(grant!=attempt && grant!=root && attempt!=root)
        return binary(grant)+binary(attempt)+java.security.MessageDigest.getInstance("SHA-256").digest(binding)
    }
    fun receiptDigest(bytes:ByteArray):String=java.security.MessageDigest.getInstance("SHA-256")
        .digest(bytes).joinToString(""){(it.toInt() and 255).toString(16).padStart(2,'0')}

    private fun checkedReceipt(raw: ByteArray, grant: String, attempt: String,
        binding: MyFmUploadBinding, lease: String?): ByteArray {
        val facts = MyFmUploadWire.retirement(raw)
        check(facts.grant == grant && facts.attempt == attempt && facts.binding == binding &&
            (lease == null || facts.lease == lease))
        return raw.copyOf()
    }
}
