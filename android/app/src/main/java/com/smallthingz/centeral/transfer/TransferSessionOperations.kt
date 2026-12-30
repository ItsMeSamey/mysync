package com.smallthingz.centeral.transfer

import java.security.SecureRandom
import org.json.JSONArray
import org.json.JSONObject

internal class TransferProviderFailure(val code: String) : IllegalStateException(
    if (code in setOf("account_changed", "provider_changed")) "The transfer owner changed. Resolve the saved operation."
    else "The Provider could not complete this transfer operation.",
)

internal data class TransferOperationId(val namespace: String, val sequence: Long) {
    init { require(Regex("[0-9a-f]{32}").matches(namespace) && sequence > 0) }
    fun json(): JSONObject = JSONObject().put("namespace", namespace).put("sequence", sequence)
}

/** Serialized immutable arguments prevent callers from modifying an allocated intent. */
internal data class TransferOperationIntent(val id: TransferOperationId, private val encoded: String) {
    fun json(): JSONObject = JSONObject(encoded)
    val transferId: String get() = json().transferString("transfer_id")
    fun request(): JSONObject = json().getJSONObject("request")
}

/** Owned only by the controller's serial worker. One unresolved operation per account/app
 * makes every retirement prefix contiguous; never reclaim a higher entry across a hole. */
internal class TransferSessionOperations(private val queue: TransferQueueStore, private val wire: TransferTransport) {
    private var returnedButUncommitted: JSONObject? = null
    private var returnedIntent: TransferOperationIntent? = null

    fun pending(): TransferOperationIntent? {
        val ledger = find(queue.readSnapshot()) ?: return null
        return ledger.optJSONObject("intent")?.let { intent(ledger, it) }
    }
    fun retirementAcknowledged(operation: TransferOperationId): Boolean {
        val ledger = find(queue.readSnapshot()) ?: return false
        return ledger.transferString("namespace") == operation.namespace && ledger.transferLong("retired_through") >= operation.sequence
    }

    fun begin(transferId: String, recipient: TransferRecipient, offer: TransferOffer): TransferOperationIntent {
        val snapshot = queue.readSnapshot()
        val ledgers = snapshot.getJSONArray("operations")
        val localDevice = wire.localDeviceId().also(::validateDevice)
        val ledger = find(snapshot) ?: JSONObject().put("account_id", wire.owner.accountId)
            .put("app_id", wire.appId).put("device_id", localDevice).put("namespace", nonce())
            .put("next_sequence", 1L).put("retired_through", 0L).also { ledgers.put(it) }
        check(ledger.transferString("device_id") == localDevice) { "The original transfer device changed" }
        check(!ledger.has("intent")) { "Resolve the previous file-session operation first" }
        val sequence = ledger.transferLong("next_sequence")
        check(sequence < Long.MAX_VALUE) { "The file-session operation sequence is exhausted" }
        val request = JSONObject().put("target", recipient.target(wire.owner.accountId))
            .put("protocol", TRANSFER_PROTOCOL).put("transport", "reliable_stream").put("metadata", offer.metadata())
        val value = JSONObject().put("sequence", sequence).put("transfer_id", transferId)
            .put("origin_provider", wire.owner.providerGeneration).put("origin_generation", wire.owner.accountGeneration)
            .put("request", request).put("closing", false)
        ledger.put("next_sequence", sequence + 1).put("intent", value)
        val row = outgoing(snapshot, transferId)
        check(TransferOffer.fromJson(row.getJSONObject("offer")) == offer && offer.id == transferId)
        check(row.transferString("peer_account") == recipient.accountId && row.transferString("peer_device") == recipient.deviceId)
        row.put("state", "opening").put("provider_generation", wire.owner.providerGeneration)
        row.remove("session_id"); row.remove("session_closed")
        queue.writeSnapshot(snapshot)
        return intent(ledger, value)
    }

    fun admit(operation: TransferOperationIntent, cancelled: () -> Boolean = { false }): JSONObject {
        requireCurrent(operation)
        val current = checkNotNull(pending()).json()
        check(current.transferString("origin_provider") == wire.owner.providerGeneration &&
            current.transferLong("origin_generation") == wire.owner.accountGeneration)
        check(!current.getBoolean("closing"))
        check(!cancelled()) { "Transfer cleanup began before admission; the reserved operation needs retirement" }
        val session = wire.openOperation(operation)
        // Keep a returned identifier owned even if validation or disk persistence fails.
        returnedButUncommitted = JSONObject(session.toString())
        returnedIntent = operation
        validateOwnedSession(operation, session)
        mutate(operation) { value -> value.put("observed", session).put("verified_provider", wire.owner.providerGeneration) }
        returnedButUncommitted = null; returnedIntent = null
        return session
    }

    /** Explicit bounded cleanup; never replays Open or turns missing history into success. */
    fun settle(operation: TransferOperationIntent) {
        requireCurrent(operation)
        mutate(operation) { it.put("closing", true) }
        repeat(3) {
            val current = checkNotNull(pending())
            check(current.id == operation.id)
            val value = current.json()
            val session = try { wire.sessionOperation(current.id) } catch (failure: TransferProviderFailure) {
                if (failure.code != "operation_retired" || !value.has("retire_provider")) throw failure
                finishRetirement(current)
                return
            }
            if (session != null) {
                validateOwnedSession(current, session)
                mutate(current) { it.put("observed", session).put("verified_provider", wire.owner.providerGeneration) }
                if (session.transferString("status") !in setOf("closed", "rejected")) {
                    wire.close(session.transferString("id"))
                    return@repeat // A successful Close still needs the durable terminal record.
                }
                mutate(current) { it.put("terminal", true) }
            } else {
                val sameProvider = value.transferString("origin_provider") == wire.owner.providerGeneration ||
                    value.optString("verified_provider") == wire.owner.providerGeneration
                check(sameProvider && !value.has("observed")) {
                    "The original Provider operation remains unresolved. No replacement offer was opened."
                }
                mutate(current) { it.put("cancelled_hole", true) }
            }
            mutate(current) { it.put("retire_provider", wire.owner.providerGeneration) }
            try {
                wire.retireOperations(current.id.namespace, current.id.sequence)
            } catch (failure: TransferProviderFailure) {
                if (failure.code == "operation_active") return@repeat
                throw failure
            }
            finishRetirement(current)
            return
        }
        error("The original offer is still closing. Resolve this same operation again.")
    }

    /** Automatic/explicit status recovery only. Observe the original operation,
     * never Close an active session, replay Open, or infer terminal from absence. */
    fun settleObservedTerminal(operation: TransferOperationIntent): Boolean {
        requireCurrent(operation)
        val current = checkNotNull(pending())
        check(current.id == operation.id)
        val value = current.json()
        val session = try { wire.sessionOperation(current.id) } catch (failure: TransferProviderFailure) {
            if (failure.code != "operation_retired" || !value.has("retire_provider")) throw failure
            finishRetirement(current)
            return true
        } ?: return false
        validateOwnedSession(current, session)
        if (session.transferString("status") !in setOf("closed", "rejected")) return false
        mutate(current) {
            it.put("closing", true).put("observed", session)
                .put("verified_provider", wire.owner.providerGeneration).put("terminal", true)
                .put("retire_provider", wire.owner.providerGeneration)
        }
        wire.retireOperations(current.id.namespace, current.id.sequence)
        finishRetirement(current)
        return true
    }

    /** Storage failure never becomes retirement success. Only an exact queried record can
     * authorize closure on another Provider generation; no writes or admission occur here. */
    fun closeReturnedAfterStorageFailure() {
        val operation = returnedIntent ?: return
        val observed = returnedButUncommitted ?: return
        validateOwnedSession(operation, observed)
        val queried = wire.sessionOperation(operation.id) ?: return
        validateOwnedSession(operation, queried)
        check(queried.transferString("id") == observed.transferString("id") &&
            queried.transferLong("created_at") == observed.transferLong("created_at"))
        wire.close(queried.transferString("id"))
    }

    private fun validateOwnedSession(operation: TransferOperationIntent, session: JSONObject) {
        validateSession(operation, session)
        check(session.transferString("owner_app") == wire.appId)
    }

    private fun requireCurrent(operation: TransferOperationIntent) {
        val snapshot = queue.readSnapshot()
        val ledger = checkNotNull(find(snapshot))
        check(ledger.transferString("device_id") == wire.localDeviceId()) { "The original transfer device changed" }
        val current = checkNotNull(ledger.optJSONObject("intent"))
        check(intent(ledger, current).id == operation.id)
        check(equalJson(current.getJSONObject("request"), operation.request())) { "The saved operation intent changed" }
        check(current.transferString("transfer_id") == operation.transferId)
    }

    private fun mutate(operation: TransferOperationIntent, action: (JSONObject) -> Unit) {
        val snapshot = queue.readSnapshot()
        val ledger = checkNotNull(find(snapshot))
        val value = ledger.getJSONObject("intent")
        check(intent(ledger, value).id == operation.id && equalJson(value.getJSONObject("request"), operation.request()))
        action(value)
        queue.writeSnapshot(snapshot)
    }

    private fun finishRetirement(operation: TransferOperationIntent) {
        val snapshot = queue.readSnapshot()
        val ledger = checkNotNull(find(snapshot))
        val value = ledger.getJSONObject("intent")
        check(intent(ledger, value).id == operation.id && value.has("retire_provider"))
        check(ledger.transferLong("retired_through") + 1 == operation.id.sequence)
        val row = outgoing(snapshot, operation.transferId)
        // Keep authenticated rejection distinct even when no terminal event was delivered.
        // The exact validated observation is persisted before Provider retirement, so a
        // lost retirement reply or process restart retains this outcome.
        if (row.transferString("state") !in setOf("completed", "cancelled", "declined")) {
            val rejected = value.optJSONObject("observed")?.optString("status") == "rejected"
            row.put("state", if (rejected) "declined" else "interrupted")
        }
        row.put("session_closed", true)
        ledger.put("retired_through", operation.id.sequence).remove("intent")
        queue.writeSnapshot(snapshot)
        returnedButUncommitted = null; returnedIntent = null
    }

    private fun outgoing(snapshot: JSONObject, transferId: String): JSONObject {
        val rows = snapshot.getJSONArray("outgoing")
        return (0 until rows.length()).map(rows::getJSONObject).single {
            it.transferString("local_account") == wire.owner.accountId && it.transferString("id") == transferId
        }
    }
    private fun find(snapshot: JSONObject): JSONObject? = snapshot.getJSONArray("operations").let { values ->
        (0 until values.length()).map(values::getJSONObject).singleOrNull {
            it.transferString("account_id") == wire.owner.accountId && it.transferString("app_id") == wire.appId
        }
    }
    private fun intent(ledger: JSONObject, value: JSONObject) = TransferOperationIntent(
        TransferOperationId(ledger.transferString("namespace"), value.transferLong("sequence")), value.toString(),
    )

    companion object {
        private fun nonce(): String = ByteArray(16).also(SecureRandom()::nextBytes)
            .joinToString("") { "%02x".format(it.toInt() and 255) }
        private fun validateDevice(value: String) { require(Regex("[0-9a-f]{64}").matches(value)) }
        private fun keys(value: JSONObject, required: Set<String>, optional: Set<String> = emptySet()) {
            val found = value.keys().asSequence().toSet()
            require(found.containsAll(required) && found.all { it in required || it in optional })
        }
        private fun bounded(value: String) { require(value.isNotBlank() && value.length <= 256) }
        internal fun equalJson(left: JSONObject, right: JSONObject): Boolean {
            val names = left.keys().asSequence().toSet()
            return names == right.keys().asSequence().toSet() && names.all { name ->
                val a = left.get(name); val b = right.get(name)
                if (a is JSONObject && b is JSONObject) equalJson(a, b) else a == b
            }
        }
        internal fun validateSession(operation: TransferOperationIntent, session: JSONObject) {
            keys(session, setOf("id", "owner_app", "target", "protocol", "transport", "status", "metadata", "created_at"))
            bounded(session.transferString("id"))
            bounded(session.transferString("owner_app"))
            require(session.transferString("status") in setOf("requested", "open", "closed", "rejected"))
            session.transferLong("created_at")
            val request = operation.request()
            require(equalJson(session.getJSONObject("target"), request.getJSONObject("target")) &&
                equalJson(session.getJSONObject("metadata"), request.getJSONObject("metadata")) &&
                session.transferString("protocol") == request.transferString("protocol") &&
                session.transferString("transport") == request.transferString("transport"))
            val old = operation.json().optJSONObject("observed")
            if (old != null) require(old.transferString("id") == session.transferString("id") &&
                old.transferLong("created_at") == session.transferLong("created_at"))
        }
        internal fun validateLedgers(snapshot: JSONObject) {
            val values = snapshot.getJSONArray("operations")
            require(values.length() <= 256)
            val owners = mutableSetOf<Pair<String, String>>()
            val namespaces = mutableSetOf<String>()
            val rows = snapshot.getJSONArray("outgoing")
            for (index in 0 until values.length()) {
                val ledger = values.getJSONObject(index)
                keys(ledger, setOf("account_id", "app_id", "device_id", "namespace", "next_sequence", "retired_through"), setOf("intent"))
                validateDevice(ledger.transferString("account_id")); validateDevice(ledger.transferString("device_id"))
                val app = ledger.transferString("app_id").also(::bounded)
                require(owners.add(ledger.transferString("account_id") to app))
                val namespace = ledger.transferString("namespace")
                require(Regex("[0-9a-f]{32}").matches(namespace) && namespaces.add(namespace))
                val next = ledger.transferLong("next_sequence")
                val retired = ledger.transferLong("retired_through")
                require(next > 0 && retired < Long.MAX_VALUE)
                val value = if (ledger.has("intent")) ledger.getJSONObject("intent") else null
                if (value == null) { require(next == retired + 1); continue }
                keys(value, setOf("sequence", "transfer_id", "origin_provider", "origin_generation", "request", "closing"),
                    setOf("observed", "verified_provider", "terminal", "cancelled_hole", "retire_provider"))
                val sequence = value.transferLong("sequence")
                require(sequence == retired + 1 && sequence < Long.MAX_VALUE && next == sequence + 1)
                value.transferLong("origin_generation")
                bounded(value.transferString("origin_provider"))
                require(value.get("closing") is Boolean)
                for (key in listOf("terminal", "cancelled_hole")) if (value.has(key)) require(value.get(key) == true)
                for (key in listOf("verified_provider", "retire_provider")) if (value.has(key)) bounded(value.transferString(key))
                val transferId = value.transferString("transfer_id")
                val row = (0 until rows.length()).map(rows::getJSONObject).single {
                    it.transferString("local_account") == ledger.transferString("account_id") && it.transferString("id") == transferId
                }
                val offer = TransferOffer.fromJson(row.getJSONObject("offer"))
                val request = value.getJSONObject("request")
                keys(request, setOf("target", "protocol", "transport", "metadata"))
                require(offer.id == transferId && equalJson(request.getJSONObject("metadata"), offer.metadata()))
                require(equalJson(request.getJSONObject("target"), TransferRecipient(row.transferString("peer_account"),
                    row.transferString("peer_device")).target(ledger.transferString("account_id"))))
                require(request.transferString("protocol") == TRANSFER_PROTOCOL && request.transferString("transport") == "reliable_stream")
                val operation = TransferOperationIntent(TransferOperationId(namespace, sequence), value.toString())
                (if (value.has("observed")) value.getJSONObject("observed") else null)?.let {
                    validateSession(operation, it)
                    require(it.transferString("owner_app") == app)
                }
                if (value.has("terminal")) require(value.getJSONObject("observed").transferString("status") in setOf("closed", "rejected"))
                if (value.has("retire_provider")) require(value.optBoolean("closing") && (value.has("terminal") || value.has("cancelled_hole")))
            }
        }
    }
}
