package com.smallthingz.centeral.managedsync

import android.content.Context
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.PreparedDashboardOutcome
import com.smallthingz.centeral.network.VpnJournalStorage
import com.smallthingz.centeral.transfer.transferPrivateRoot
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.security.MessageDigest
import java.util.UUID
import com.smallthingz.centeral.transfer.PRIVATE_OPEN_CLOEXEC

internal interface RemovalJournal {
    fun read(): JSONObject?
    fun write(value: JSONObject)
}

internal class ManagedRemovalRecoveryRow private constructor(
    val accountId: String,
    val appId: String,
    val displayName: String,
    val id: String,
    internal val providerGeneration: String,
    private val namespace: String,
    private val sequence: Long,
    private val expected: String,
) {
    internal fun matches(value: JSONObject): Boolean {
        val active = value.optJSONObject("active") ?: return false
        return value.getString("account") == accountId && value.getString("app_id") == appId &&
            value.getString("namespace") == namespace && active.getLong("sequence") == sequence &&
            active.getString("provider_generation") == providerGeneration &&
            sameRemovalJson(active.getJSONObject("expected"), JSONObject(expected))
    }
    companion object {
        internal fun fromLedger(value: JSONObject): ManagedRemovalRecoveryRow? {
            val account = value.getString("account"); val appId = value.getString("app_id")
            validateRemovalJournal(value, account, appId)
            val active = value.optJSONObject("active") ?: return null
            val expected = active.getJSONObject("expected")
            val namespace = value.getString("namespace"); val sequence = active.getLong("sequence")
            return ManagedRemovalRecoveryRow(account, appId, expected.getJSONObject("app").getString("display_name"),
                "${removalFileName(account, appId)}:$namespace:$sequence", active.getString("provider_generation"),
                namespace, sequence, expected.toString())
        }
    }
}

/** Reuses the checked private-file publication primitive; no transfer/VPN ledger is modified. */
internal class ManagedRemovalJournal(context: Context, private val account: String, private val appId: String,
    syncDirectory: (File) -> Unit = VpnJournalStorage::syncDirectory,
) : RemovalJournal {
    private val directory = File(transferPrivateRoot(context), "managed-app-removals-v1")
    private val file: File
    private var observed = false
    init {
        if (!directory.exists()) check(directory.mkdir())
        check(directory.canonicalFile == directory.absoluteFile && OsConstants.S_ISDIR(Os.lstat(directory.path).st_mode))
        // Reconcile a prior mkdir whose parent sync failed before any durable admission.
        syncDirectory(directory)
        syncDirectory(checkNotNull(directory.parentFile))
        file = File(directory, removalFileName(account, appId))
    }
    @Synchronized override fun read(): JSONObject? {
        val value = VpnJournalStorage.read(file, ::validate, ::replacement)
        check(value != null || !observed) { "The original app removal journal disappeared" }
        if (value != null) observed = true
        return value
    }
    @Synchronized override fun write(value: JSONObject) {
        VpnJournalStorage.write(file, value, false, ::validate, ::replacement)
        observed = true
    }
    private fun validate(value: JSONObject) = validateRemovalJournal(value, account, appId)
    private fun replacement(old: JSONObject, next: JSONObject) = validateRemovalReplacement(old, next)

    companion object {
        /** Read-only discovery: complete staging is validated, never promoted by a startup scan. */
        fun discover(context: Context, account: String): List<ManagedRemovalRecoveryRow> {
            require(Regex("[0-9a-f]{64}").matches(account))
            val directory = File(transferPrivateRoot(context), "managed-app-removals-v1")
            val stat = try { Os.lstat(directory.path) } catch (failure: android.system.ErrnoException) {
                if (failure.errno == OsConstants.ENOENT) return emptyList() else throw failure
            }
            check(directory.canonicalFile == directory.absoluteFile && OsConstants.S_ISDIR(stat.st_mode) && stat.st_uid == Os.getuid())
            val entries = checkNotNull(directory.listFiles()) { "Saved app removals could not be listed" }
            check(entries.size <= 4096) { "Saved app removal discovery exceeds its bound" }
            val names = linkedSetOf<String>()
            for (entry in entries) {
                when {
                    Regex("[0-9a-f]{64}\\.json").matches(entry.name) -> names += entry.name
                    Regex("[0-9a-f]{64}\\.json\\.next").matches(entry.name) -> names += entry.name.removeSuffix(".next")
                    Regex("[0-9a-f]{64}\\.json\\.failed-[0-9a-f]{32}").matches(entry.name) -> Unit
                    else -> error("An unrecognized saved app removal file needs review")
                }
            }
            val result = mutableListOf<ManagedRemovalRecoveryRow>()
            for (name in names.sorted()) {
                fun validate(value: JSONObject) {
                    val owner = value.getString("account"); val app = value.getString("app_id")
                    check(removalFileName(owner, app) == name) { "The saved app removal filename does not match its owner" }
                    validateRemovalJournal(value, owner, app)
                }
                val committed = readRemovalDiscovery(File(directory, name))?.also(::validate)
                val staged = readRemovalDiscovery(File(directory, "$name.next"))?.also(::validate)
                if (committed != null && staged != null) {
                    check(committed.getString("account") == staged.getString("account") && committed.getString("app_id") == staged.getString("app_id"))
                    validateRemovalReplacement(committed, staged)
                }
                val value = checkNotNull(staged ?: committed)
                if (value.getString("account") == account) ManagedRemovalRecoveryRow.fromLedger(value)?.let(result::add)
            }
            return result.toList()
        }
    }
}

private fun removalFileName(account: String, appId: String): String = MessageDigest.getInstance("SHA-256")
    .digest((account + "\u0000" + appId).toByteArray()).joinToString("") { "%02x".format(it.toInt() and 255) } + ".json"

private fun readRemovalDiscovery(file: File): JSONObject? {
    val fd = try { Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC, 0) }
        catch (failure: android.system.ErrnoException) { if (failure.errno == OsConstants.ENOENT) return null else throw failure }
    return FileInputStream(fd).use { stream ->
        val before = Os.fstat(stream.fd)
        check(OsConstants.S_ISREG(before.st_mode) && before.st_uid == Os.getuid() &&
            before.st_nlink == 1L && (before.st_mode and 0xfff) == 0x180 && before.st_size in 0L..65_536L)
        val output = java.io.ByteArrayOutputStream()
        val buffer = ByteArray(4096)
        while (true) {
            val count = stream.read(buffer)
            if (count < 0) break
            check(output.size() + count <= 65_536)
            output.write(buffer, 0, count)
        }
        val bytes = output.toByteArray()
        val after = Os.fstat(stream.fd)
        check(bytes.size <= 65_536 && before.st_size == after.st_size && before.st_mtime == after.st_mtime && bytes.size.toLong() == after.st_size)
        val text = bytes.toString(Charsets.UTF_8)
        check(text.toByteArray(Charsets.UTF_8).contentEquals(bytes))
        JSONObject(text)
    }
}

private fun validateRemovalReplacement(old: JSONObject, next: JSONObject) {
        check(old.getString("namespace") == next.getString("namespace"))
        val oldNext = old.getLong("next_sequence")
        val nextNext = next.getLong("next_sequence")
        check(nextNext == oldNext || (oldNext < Long.MAX_VALUE && nextNext == oldNext + 1))
        check(next.getLong("acknowledged_through") >= old.getLong("acknowledged_through"))
        val active = old.optJSONObject("active")
        val replacement = next.optJSONObject("active")
        if (active != null) {
            if (replacement == null) {
                check(active.optJSONObject("receipt") != null && next.getLong("acknowledged_through") == active.getLong("sequence"))
            } else {
                check(active.getLong("sequence") == replacement.getLong("sequence") &&
                    sameRemovalJson(active.getJSONObject("expected"), replacement.getJSONObject("expected")) &&
                    active.getString("provider_generation") == replacement.getString("provider_generation"))
                check(!active.getBoolean("dispatched") || replacement.getBoolean("dispatched"))
                active.optJSONObject("receipt")?.let { check(removalReceiptAdvances(it, replacement.getJSONObject("receipt"))) }
            }
        } else if (replacement != null) {
            check(replacement.getLong("sequence") == oldNext && next.getLong("next_sequence") == oldNext + 1)
        }
}

internal enum class RemovalDispatch { Preparation, Action, Cleanup }

/** The transport dispatches fixed typed requests under the original account and a checked Provider. */
internal class ManagedRemovalOperation(
    private val account: String,
    private val appId: String,
    private val originalProvider: String,
    private val journal: RemovalJournal,
    private val request: (JSONObject, RemovalDispatch, String?) -> JSONObject,
    private val joinedFence: ((JSONObject, JSONObject, RemovalDispatch) -> JSONObject)? = null,
) {
    private var operation: JSONObject? = null
    private var fresh = false
    private var restored = false
    private var acknowledged = false

    fun restore(row: ManagedRemovalRecoveryRow) {
        check(operation == null && row.accountId == account && row.appId == appId)
        val saved = checkNotNull(journal.read()) { "The original saved removal is no longer available" }
        validateRemovalJournal(saved, account, appId)
        check(row.matches(saved)) { "The saved app removal changed. Refresh recovery before continuing." }
        operation = JSONObject(saved.getJSONObject("active").toString())
        restored = true
        fresh = false
    }

    /** Returns false for recovery of an earlier intent; that grants no new managed-stop authority. */
    fun prepare(reviewedBinding: JSONObject): Boolean {
        if (operation != null) return !restored
        var saved = journal.read()
        saved?.let { validateRemovalJournal(it, account, appId) }
        saved?.optJSONObject("active")?.let {
            operation = JSONObject(it.toString()); restored = true; return false
        }
        validateRemovalBinding(reviewedBinding, account, appId)
        val response = request(JSONObject().put("operation", "get_app_registration_binding"), RemovalDispatch.Preparation, originalProvider)
        check(response.getString("result") == "app_registration_binding") { "The app registration snapshot is unavailable" }
        val current = response.optJSONObject("data") ?: error("This app is no longer registered")
        validateRemovalBinding(current, account, appId)
        check(sameRemovalJson(current, reviewedBinding)) { "The app registration changed after review. Review this app again." }
        val expected = JSONObject(reviewedBinding.toString())
        saved?.takeIf { it.getLong("acknowledged_through") > 0 }?.let {
            val retired = request(JSONObject().put("operation", "retire_app_unregister_through")
                .put("namespace", it.getString("namespace")).put("through", it.getLong("acknowledged_through"))
                .put("expected_account", account), RemovalDispatch.Preparation, null)
            check(retired.getString("result") == "applied") { "Previous acknowledged removal receipts could not be retired" }
        }
        if (saved == null) saved = JSONObject().put("version", 1).put("account", account).put("app_id", appId)
            .put("namespace", UUID.randomUUID().toString().replace("-", "")).put("next_sequence", 1L)
            .put("acknowledged_through", 0L).put("active", JSONObject.NULL)
        val ledger = checkNotNull(saved)
        val sequence = ledger.getLong("next_sequence")
        check(sequence in 1 until Long.MAX_VALUE) { "The app removal operation sequence is exhausted" }
        val intent = JSONObject().put("sequence", sequence).put("expected", expected)
            .put("provider_generation", originalProvider).put("dispatched", false).put("receipt", JSONObject.NULL)
        ledger.put("active", intent).put("next_sequence", sequence + 1)
        journal.write(ledger)
        operation = JSONObject(intent.toString())
        fresh = true
        return true
    }

    fun execute(): PreparedDashboardOutcome = outcome {
        val intent = checkNotNull(operation)
        if (!fresh) return@outcome terminalOrCancel(RemovalDispatch.Action)
        fresh = false
        val saved = checkNotNull(journal.read())
        val active = saved.getJSONObject("active")
        check(active.getLong("sequence") == intent.getLong("sequence") && sameRemovalJson(active.getJSONObject("expected"), intent.getJSONObject("expected")))
        active.put("dispatched", true)
        journal.write(saved)
        intent.put("dispatched", true)
        val response = request(operationRequest("unregister_app_idempotent", intent, expected = true),
            RemovalDispatch.Action, intent.getString("provider_generation"))
        saveReceipt(response)
    }

    /** Query first; only explicit cancellation may fence an absent/delayed original dispatch. */
    fun reconcile(): PreparedDashboardOutcome = outcome { terminalOrCancel(RemovalDispatch.Action) }

    fun settleBeforeRelease() {
        val result = outcome { terminalOrCancel(RemovalDispatch.Cleanup) }
        check(result is PreparedDashboardOutcome.Completed) {
            (result as PreparedDashboardOutcome.Uncertain).error
        }
    }

    fun acknowledgeAndRetire() {
        val intent = checkNotNull(operation)
        val saved = checkNotNull(journal.read())
        validateRemovalJournal(saved, account, appId)
        val sequence = intent.getLong("sequence")
        if (!acknowledged) {
            val active = saved.optJSONObject("active")
            if (active != null) {
                check(active.getLong("sequence") == sequence && sameRemovalJson(active.getJSONObject("expected"), intent.getJSONObject("expected")))
                check(active.optJSONObject("receipt") != null)
                saved.put("active", JSONObject.NULL).put("acknowledged_through", sequence)
                journal.write(saved)
            } else check(saved.getLong("acknowledged_through") >= sequence)
            acknowledged = true
        }
        val reply = request(JSONObject().put("operation", "retire_app_unregister_through")
            .put("namespace", saved.getString("namespace")).put("through", sequence).put("expected_account", account),
            RemovalDispatch.Cleanup, null)
        check(reply.getString("result") == "applied") { "The acknowledged app removal receipt retirement is unconfirmed" }
    }

    private fun terminalOrCancel(dispatch: RemovalDispatch): JSONObject {
        val intent = checkNotNull(operation)
        intent.optJSONObject("receipt")?.takeIf { closesOriginalRemoval(it, intent) }?.let { return it }
        val query = request(operationRequest("get_app_unregister_operation", intent, expected = false), dispatch, null)
        check(query.getString("result") == "app_unregister_operation") { "The original app removal query is unconfirmed" }
        check(query.has("data") && (query.isNull("data") || query.get("data") is JSONObject)) { "The app removal query record is malformed" }
        val receipt = if (!query.isNull("data")) saveReceipt(query)
        else saveReceipt(request(operationRequest("cancel_app_unregister_operation", intent, expected = true), dispatch, null))
        if (closesOriginalRemoval(receipt, intent)) return receipt
        val fence = joinedFence ?: return receipt
        val operationId = operationRequest("get_app_unregister_operation", intent, expected = false).getJSONObject("operation_id")
        return saveReceipt(fence(operationId, intent.getJSONObject("expected"), dispatch))
    }

    private fun operationRequest(name: String, intent: JSONObject, expected: Boolean): JSONObject {
        val saved = checkNotNull(journal.read())
        return JSONObject().put("operation", name).put("operation_id", JSONObject()
            .put("namespace", saved.getString("namespace")).put("sequence", intent.getLong("sequence")))
            .apply { if (expected) put("expected", intent.getJSONObject("expected")) else put("expected_account", account) }
    }

    private fun saveReceipt(response: JSONObject): JSONObject {
        check(response.getString("result") == "app_unregister_operation") { "The app removal has no durable terminal receipt" }
        val receipt = response.getJSONObject("data")
        val intent = checkNotNull(operation)
        val saved = checkNotNull(journal.read())
        validateRemovalReceipt(receipt, saved.getString("namespace"), intent.getLong("sequence"), intent.getJSONObject("expected"))
        val active = checkNotNull(saved.optJSONObject("active"))
        check(active.getLong("sequence") == intent.getLong("sequence") && sameRemovalJson(active.getJSONObject("expected"), intent.getJSONObject("expected")))
        active.optJSONObject("receipt")?.let { check(removalReceiptAdvances(it, receipt)) }
        active.put("receipt", receipt)
        journal.write(saved)
        intent.put("receipt", receipt)
        return receipt
    }

    private fun outcome(block: () -> JSONObject): PreparedDashboardOutcome = try {
        val receipt = block()
        val result = receipt.getJSONObject("outcome")
        val intent = checkNotNull(operation)
        check(closesOriginalRemoval(receipt, intent)) {
            "The replacement Provider receipt does not prove that the original removal dispatch finished"
        }
        PreparedDashboardOutcome.Completed(when (result.getString("kind")) {
            "applied" -> if (restored) "The previous app removal finished. Refresh before removing another registration." else null
            "cancelled" -> "The original app removal was cancelled. Choose Remove again if still needed."
            "rejected" -> when (result.getString("reason")) {
                "provider_changed" -> "The Provider restarted before removal. Refresh and choose Remove again."
                "registration_missing" -> "The original app registration is already absent."
                "registration_changed" -> "The app registration changed. Refresh and choose Remove again."
                else -> "Existing resource cleanup must finish before this app can be removed."
            }
            else -> error("Unknown removal receipt")
        })
    } catch (failure: Throwable) {
        PreparedDashboardOutcome.Uncertain(failure.message ?: "The original app removal receipt is unavailable")
    }
}

private fun validateRemovalJournal(value: JSONObject, account: String, appId: String) {
    check(value.keys().asSequence().toSet() == setOf("version", "account", "app_id", "namespace", "next_sequence", "acknowledged_through", "active"))
    check(value.getInt("version") == 1 && value.getString("account") == account && value.getString("app_id") == appId)
    val namespace = value.getString("namespace"); check(Regex("[0-9a-f]{32}").matches(namespace))
    val next = value.removalLong("next_sequence"); val through = value.removalLong("acknowledged_through")
    check(next > 0 && through >= 0 && through < next)
    check(value.isNull("active") || value.get("active") is JSONObject)
    if (value.isNull("active")) check(next == through + 1)
    value.optJSONObject("active")?.let { active ->
        check(active.keys().asSequence().toSet() == setOf("sequence", "expected", "provider_generation", "dispatched", "receipt"))
        check(active.get("dispatched") is Boolean)
        val sequence = active.removalLong("sequence"); check(sequence == next - 1 && sequence == through + 1)
        check(Regex("[0-9a-f]{64}").matches(active.getString("provider_generation")))
        val expected = active.getJSONObject("expected"); validateRemovalBinding(expected, account, appId)
        check(active.isNull("receipt") || active.get("receipt") is JSONObject)
        active.optJSONObject("receipt")?.let { validateRemovalReceipt(it, namespace, sequence, expected) }
    }
}
internal fun validateRemovalBinding(value: JSONObject, account: String, appId: String) {
    check(value.keys().asSequence().toSet() == setOf("account_public_key", "provider_instance", "app", "registration_revision"))
    check(listOf("account_public_key", "provider_instance", "registration_revision").all { value.get(it) is String })
    check(Regex("[0-9a-f]{64}").matches(account))
    check(appId.toByteArray().size in 1..1024)
    check(value.getString("account_public_key") == account && Regex("[0-9a-f]{32}").matches(value.getString("provider_instance")))
    check(value.getString("registration_revision").toByteArray().size in 1..256)
    val app = value.getJSONObject("app"); check(app.getString("id") == appId)
    check(app.keys().asSequence().toSet() == setOf("id", "display_name", "protocols"))
    check(app.get("display_name") is String && app.getString("display_name").isNotBlank() && app.getString("display_name").toByteArray().size <= 256)
    val protocols = app.getJSONArray("protocols")
    check(protocols.length() <= 64)
    for (index in 0 until protocols.length()) {
        val protocol = protocols.get(index); check(protocol is String)
        check(protocol.toByteArray().size in 1..255 && protocol.none { Character.isISOControl(it) })
    }
}
private fun validateRemovalReceipt(value: JSONObject, namespace: String, sequence: Long, expected: JSONObject) {
    val required = setOf("operation_id", "expected", "decision_provider_instance", "outcome")
    val keys = value.keys().asSequence().toSet()
    check(keys.containsAll(required) && keys.all { it in required || it == "closure_basis" })
    check(Regex("[0-9a-f]{32}").matches(value.getString("decision_provider_instance")))
    val id = value.getJSONObject("operation_id")
    check(id.keys().asSequence().toSet() == setOf("namespace", "sequence"))
    check(id.getString("namespace") == namespace && id.removalLong("sequence") == sequence)
    check(sameRemovalJson(value.getJSONObject("expected"), expected))
    val outcome = value.getJSONObject("outcome")
    when (outcome.getString("kind")) {
        "applied", "cancelled" -> check(outcome.keys().asSequence().toSet() == setOf("kind"))
        "rejected" -> check(outcome.keys().asSequence().toSet() == setOf("kind", "reason") &&
            outcome.getString("reason") in setOf("provider_changed", "registration_missing", "registration_changed", "resource_deletion_limit"))
        else -> error("Unknown app removal outcome")
    }
    if (value.has("closure_basis") && !value.isNull("closure_basis")) {
        val basis = value.getJSONObject("closure_basis")
        check(basis.keys().asSequence().toSet() == setOf("kind", "provider_instance", "retirement_id"))
        check(basis.getString("kind") == "joined_original_provider" &&
            basis.getString("provider_instance") == expected.getString("provider_instance") &&
            basis.removalLong("retirement_id") > 0 && outcome.getString("kind") in setOf("cancelled", "rejected") &&
            value.getString("decision_provider_instance") != expected.getString("provider_instance"))
    }
}
private fun closesOriginalRemoval(receipt: JSONObject, intent: JSONObject): Boolean =
    receipt.getString("decision_provider_instance") == intent.getJSONObject("expected").getString("provider_instance") ||
        receipt.optJSONObject("closure_basis") != null ||
        (!intent.getBoolean("dispatched") && receipt.getJSONObject("outcome").getString("kind") == "cancelled")

private fun removalReceiptAdvances(old: JSONObject, next: JSONObject): Boolean {
    val original = JSONObject(old.toString()).apply { remove("closure_basis") }
    val replacement = JSONObject(next.toString()).apply { remove("closure_basis") }
    if (!sameRemovalJson(original, replacement)) return false
    val basis = old.optJSONObject("closure_basis") ?: return true
    return sameRemovalJson(basis, next.optJSONObject("closure_basis"))
}
private fun JSONObject.removalLong(key: String): Long = get(key).let {
    check(it is Int || it is Long); (it as Number).toLong()
}
internal fun sameRemovalJson(left: Any?, right: Any?): Boolean = when {
    left is JSONObject && right is JSONObject -> left.keys().asSequence().toSet().let { keys ->
        keys == right.keys().asSequence().toSet() && keys.all { sameRemovalJson(left.get(it), right.get(it)) }
    }
    left is org.json.JSONArray && right is org.json.JSONArray -> left.length() == right.length() &&
        (0 until left.length()).all { sameRemovalJson(left.get(it), right.get(it)) }
    left is Number && right is Number -> left.toString() == right.toString()
    else -> left == right
}
