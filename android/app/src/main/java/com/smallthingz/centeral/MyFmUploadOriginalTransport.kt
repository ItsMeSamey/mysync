package com.smallthingz.centeral

/** Exact actual SDK command delivered by the future native retained-owner
 * controller. Local sequence is transport sequencing only. Never infer the
 * SDK id from it, including Begin. */
internal class MyFmNativeUploadCommand internal constructor(
    val requestId: Long, val sequence: Long, val fingerprint: String,
    metadata: ByteArray, chunk: ByteArray?,
) {
    private val metadata = metadata.copyOf()
    private val chunk = chunk?.copyOf()
    init {
        require(requestId > 0 && sequence > 0 && localPermissionHex(fingerprint, 64))
        check(MyFmUploadWire.fingerprint(requestId, this.metadata, this.chunk) == fingerprint)
    }
    fun metadata(): ByteArray = metadata.copyOf()
    fun chunk(): ByteArray? = chunk?.copyOf()
}

internal class RetainedMyFmWork internal constructor(val command: MyFmNativeUploadCommand) {
    private var rawReply: ByteArray? = null
    @Synchronized fun retain(raw: ByteArray) {
        check(rawReply == null && raw.size in 1..MyFmUploadBrokerWire.MAX_REPLY_BYTES)
        // The wire parser transfers its bounded defensive copy here; no
        // second same-size reply allocation before native observation.
        rawReply = raw
    }
    @Synchronized fun hasReply(): Boolean = rawReply != null
    @Synchronized fun originalReply(): ByteArray = checkNotNull(rawReply).copyOf()
}

/** A concrete implementation must be the private JNI adapter to the retained
 * native Host and its independently verified app-private journal proof. This
 * interface has no fallback or implementation here, and is never exposed by
 * the generic provider. The source-only transport cannot be activated before
 * the native adapter is actually implemented and qualified. */
internal interface MyFmUploadNativeOwner {
    fun admitOpen(original: MyFmUploadOpenAttempt, proof: MyFmUploadDurableReceipt, observed:MyFmUploadObservedRoot)
    /** Retain actual acquired lease even if ownerAfter is null/stale. Return
     * exact actual native joined-open receipt digest before journal force. */
    fun observeJoinedOpen(original: MyFmUploadOpenAttempt, lease: String, ownerAfter: MyFmUploadObservedRoot?): String
    /** Only the native original route/lease may be accepted after durable proof. */
    fun publishJoinedOpen(original: MyFmUploadOpenAttempt, proof: MyFmUploadDurableReceipt): Boolean

    fun admitWork(original: MyFmUploadOpenAttempt, work: RetainedMyFmWork, proof: MyFmUploadDurableReceipt, observed:MyFmUploadObservedRoot)
    /** Retain actual SDK response before journal force, normalize and return
     * SHA256(Response.encode_for(profile)); no output if owner was stale. */
    fun observeJoinedWork(original: MyFmUploadOpenAttempt, work: RetainedMyFmWork,
        rawReply:ByteArray, ownerAfter: MyFmUploadObservedRoot?): String
    /** Exact native retained output/join evidence, or null if not complete. */
    fun publishJoinedWork(original: MyFmUploadOpenAttempt, work: RetainedMyFmWork,
        proof: MyFmUploadDurableReceipt): String?

    /** Stop native original admission and join only retained work. */
    fun retire(original: MyFmUploadOpenAttempt)
    /** Native observes actual returned exact original receipt before journal
     * force; durable proof and actual joined/staging/debt facts govern ack. */
    fun observeRetirement(original: MyFmUploadOpenAttempt, rawReceipt: ByteArray)
    fun mayAcknowledgeRetirement(original: MyFmUploadOpenAttempt, proof: MyFmUploadDurableReceipt): Boolean
    // Verify exact joined broker ACK; no local debt deletion by this callback.
    fun confirmRetirementAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String)
    fun observeOpenNotAdmitted(original:MyFmUploadOpenAttempt,exactPayload:ByteArray)
    fun mayAcknowledgeOpenNotAdmitted(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean
    fun confirmOpenNotAdmittedAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String)
}

/** One exact original transport from the native typed pending route. No
 * automatic open retry, SDK ID replay, generic alias, or replacement owner.
 * Actual MyFM response is retained before the post-effect owner observation.
 * Still source-only: native implementation, FGS typed poll, cold proof and
 * final acknowledgement/journal settlement are pending. */
internal class MyFmUploadOriginalTransport(
    private val original: MyFmUploadOpenAttempt,
    private val journal: MyFmUploadHostJournal,
    private val endpoint: MyFmUploadEndpoint,
    private val native: MyFmUploadNativeOwner,
) {
    private var nativeRetirementConfirmed=false
    internal fun hasExactNativeRetirement():Boolean=nativeRetirementConfirmed

    init {
        check(endpoint.identity == original.endpoint && journal.header.binding == original.binding &&
            journal.header.grant == original.grantToken)
    }

    fun open(): Boolean = try {
        val proof = journal.initialReceipt()
        original.beginOpen(journal, proof)
        native.admitOpen(original, proof, endpoint.observeOriginalGrant(original))
        // After actual native one-use proof only. Any exception is an
        // original uncertain attempt; no catch-and-reopen.
        val joined = endpoint.openOriginal(original, journal.header.originalBindingForTransport())
        val digest = native.observeJoinedOpen(original, joined.lease, postObservation(joined.ownerAfter))
        val durable = journal.recordJoinedOpen(joined.lease, digest)
        val live = native.publishJoinedOpen(original, durable)
        if (!live) original.retireAdmission()
        live
    } catch (failure: Throwable) {
        original.retireAdmission()
        throw failure
    }

    fun request(command: MyFmNativeUploadCommand): Boolean = try {
        original.requireLiveOwner()
        val proof = journal.reserveWork(command.requestId, command.sequence, command.metadata(), command.chunk())
        val work = original.reserveOriginalWork(command, journal, proof)
        native.admitWork(original, work, proof, endpoint.observeOriginalGrant(original))
        val after = endpoint.requestOriginal(original, journal.header.originalBindingForTransport(), work)
        // One bounded defensive copy for actual JNI observation and journal
        // hash; neither consumer mutates it, retained original remains private.
        val rawReply=work.originalReply()
        val normalized = native.observeJoinedWork(original, work, rawReply, postObservation(after))
        val durable = journal.recordJoinedWork(command.requestId, command.sequence, rawReply, normalized)
        val joined = native.publishJoinedWork(original, work, durable)
        if (joined == null) { original.retireAdmission(); false }
        else {
            journal.retainNativeOutputJoined(command.requestId, command.sequence, joined)
            original.finishOriginalWork(work)
            true
        }
    } catch (failure: Throwable) {
        original.retireAdmission()
        throw failure
    }

    private fun postObservation(after:MyFmUploadEndpointIdentity?):MyFmUploadObservedRoot? {
        if(after!=original.endpoint)return null
        // The actual lease/work reply is already retained on Original before
        // this observation. Even if the current grant is stale or unavailable,
        // native receives the exact joined reply with null authority.
        return try{endpoint.observeOriginalGrant(original)}catch(_:Exception){null}
    }

    /** Only original live cleanup. An unobserved/pending/not-admitted reply
     * remains debt here; cold recovery and exact not-admitted proof/ack are
     * separate native operations, never a reopen. */
    fun observeRetirement(): MyFmUploadBrokerWire.AbandonObservation {
        original.retireAdmission()
        if(!nativeRetirementConfirmed){
            native.retire(original)
            nativeRetirementConfirmed=true
        }
        val binding = journal.header.originalBindingForTransport()
        val lease = original.originalLeaseForCleanup()
        val result = if (lease != null) MyFmUploadBrokerWire.AbandonObservation.Retirement(
            endpoint.closeOriginal(original, binding, lease))
        else endpoint.abandonOriginal(original, binding)
        if (result is MyFmUploadBrokerWire.AbandonObservation.Retirement) {
            val raw = result.receiptForOriginalCleanup()
            native.observeRetirement(original, raw)
            val proof = journal.recordObservedRetirement(raw)
            if (!original.ackWasEntered() && native.mayAcknowledgeRetirement(original, proof) &&
                original.reserveOriginalAck()) {
                // No local owner/journal removal: actual native final
                // acknowledgement/settlement proof is a separate required
                // continuation, including lost ACK/cold exact recovery.
                endpoint.ackOriginalRetirement(original, binding, raw)
                val digest=MyFmUploadBrokerWire.receiptDigest(raw)
                original.retainObservedAck(digest)
                native.confirmRetirementAck(original,digest)
            }
        }else if(result is MyFmUploadBrokerWire.AbandonObservation.NotAdmitted){
            val payload=result.payloadForOriginalCleanup()
            native.observeOpenNotAdmitted(original,payload)
            val proof=journal.recordObservedNotAdmitted(payload)
            if(!original.ackWasEntered() && native.mayAcknowledgeOpenNotAdmitted(original,proof) &&
                original.reserveOriginalAck()){
                endpoint.ackOriginalNotAdmitted(original,binding)
                val digest=MyFmUploadBrokerWire.receiptDigest(payload)
                original.retainObservedAck(digest)
                native.confirmOpenNotAdmittedAck(original,digest)
            }
        }
        return result
    }
}
