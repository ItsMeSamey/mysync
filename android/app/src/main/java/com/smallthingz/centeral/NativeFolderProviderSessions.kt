package com.smallthingz.centeral

import android.content.Context
import android.os.Bundle
import android.os.IBinder
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONArray
import org.json.JSONObject

/** Existing Provider permission/principal gate calls this; no endpoint or credential leaves the host. */
internal object NativeFolderProviderSessions {
    private data class Entry(val principal: LocalPackagePrincipal, val owner: LocalProviderOwner,
        val token: IBinder, val session: String, val policy: LocalIntegrationGrant,
        val closed: AtomicBoolean = AtomicBoolean(false), @Volatile var reservation: String? = null, var death: IBinder.DeathRecipient? = null)
    private val entries = linkedMapOf<String, Entry>()
    private val lock = Any()

    fun call(context: Context, principal: LocalPackagePrincipal, extras: Bundle): Bundle {
        require(extras.keySet() == setOf("app_id", "expected_account", "expected_provider_generation", "request", "session", "lifetime"))
        val session = checkNotNull(extras.getString("session"))
        require(Regex("[0-9a-f]{32}").matches(session))
        val token = checkNotNull(extras.getBinder("lifetime"))
        val owner = LocalProviderOwner(checkNotNull(extras.getString("expected_account")),
            checkNotNull(extras.getString("expected_provider_generation")))
        val command = JSONObject(checkNotNull(extras.getString("request")))
        if (command.getString("action") == "close") {
            require(command.keys().asSequence().toSet() == setOf("action", "reservation"))
            val retained = synchronized(lock) { entries[session] }
                ?: error("The original folder reservation retirement is unconfirmed.")
            run {
                check(retained.principal == principal && retained.owner == owner && retained.token == token)
                requireNativeFolderCloseReservation(command, retained.reservation)
                retire(retained)
            }
            return Bundle().apply { putString("response", "{\"admission_retired\":true}") }
        }
        val access = LocalIntegrationRuntime.access(context)
        // Re-resolve installed principal/current Provider/acknowledged exact policy for every call.
        val policy = try { access.nativeFolderSessionAuthorization(principal, owner) } catch (failure: Exception) {
            val original = synchronized(lock) { entries[session] }
            if (original != null && original.token == token && original.owner == owner &&
                original.principal.packageName == principal.packageName && original.principal.uid == principal.uid) retire(original)
            throw failure
        }
        val entry = if (command.getString("action") == "reserve") {
            require(command.keys().asSequence().toSet() == setOf("action"))
            val created = Entry(principal, owner, token, session, policy)
            synchronized(lock) {
                check(session !in entries) { "Native folder session is already retained." }
                if (entries.size >= 16) return Bundle().apply {
                    putString("response", "{\"reporting_unavailable\":\"native_folder_capacity\"}")
                }
                entries[session] = created
            }
            created
        } else synchronized(lock) {
            val retained = checkNotNull(entries[session]) { "The original folder session is not retained." }
            check(!retained.closed.get() && retained.principal == principal && retained.owner == owner &&
                retained.token == token && retained.policy == policy) { "The original folder session owner changed." }
            retained
        }
        val authorization = JSONObject().put("principal", JSONObject().put("package_name", principal.packageName)
            .put("uid", principal.uid).put("signer_sha256", JSONArray(principal.signerSha256.sorted())))
            .put("policy", LocalPermissionCodec.policy(policy))
        var nativeResponseReturned = false
        try {
            val response = RustBridge.nativeFolderSession(session, owner.accountId, owner.providerGeneration,
                authorization.toString(), command.toString())
            nativeResponseReturned = true
            if (command.getString("action") == "reserve") {
                val reserved = JSONObject(response)
                if (reserved.keys().asSequence().toSet() == setOf("reporting_unavailable") &&
                    reserved.getString("reporting_unavailable") == "native_folder_capacity") {
                    entry.closed.set(true)
                    synchronized(lock) { if (entries[session] === entry) entries.remove(session) }
                    return Bundle().apply { putString("response", response) }
                }
                check(reserved.getBoolean("reserved"))
                entry.reservation = reserved.getString("reservation").also { require(Regex("[0-9a-f]{32}").matches(it)) }
                val death = IBinder.DeathRecipient { retireFromDeath(entry) }
                entry.death = death
                token.linkToDeath(death, 0)
            }
            if (entry.closed.get() || !token.isBinderAlive) {
                retire(entry)
                error("The original folder controller ended during the operation.")
            }
            if (command.optString("action") == "close") retire(entry)
            return Bundle().apply { putString("response", response) }
        } catch (failure: Exception) {
            // Never mask the original result or invent a retirement receipt.
            if (entry.reservation == null && command.getString("action") == "reserve") {
                entry.closed.set(true)
                if (!nativeResponseReturned) synchronized(lock) {
                    if (entries[session] === entry) entries.remove(session)
                }
                // A returned malformed receipt is retained unresolved. With no reply,
                // only the local row is removed: native reservation absence is unproved.
                android.util.Log.e("Centeral", "Folder reservation outcome is unknown; no execution was begun")
            } else try { retire(entry) } catch (retirement: Exception) { failure.addSuppressed(retirement) }
            throw failure
        }
    }

    private fun retire(entry: Entry) {
        entry.closed.set(true)
        // Idempotent independent fence also covers death racing an Open response.
        // A thrown/unknown receipt is never converted into a successful explicit Close.
        check(JSONObject(RustBridge.nativeFolderSessionRetire(entry.session, checkNotNull(entry.reservation))).getBoolean("admission_retired"))
        synchronized(lock) { if (entries[entry.session] === entry) entries.remove(entry.session) }
        entry.death?.let { runCatching { entry.token.unlinkToDeath(it, 0) } }
    }

    fun deniedCaller(packageName: String, uid: Int) {
        val retained = synchronized(lock) { entries.values.filter { it.principal.packageName == packageName && it.principal.uid == uid } }
        retained.forEach(::retireFromDeath)
    }

    private fun retireFromDeath(entry: Entry) {
        try { retire(entry) } catch (_: Exception) {
            android.util.Log.e("Centeral", "Folder session admission retirement outcome is unknown")
        }
    }
}

/** An unknown or stale Close cannot borrow a current entry's reservation nonce. */
internal fun requireNativeFolderCloseReservation(command: JSONObject, retained: String?) {
    val requested = command.opt("reservation")
    require(requested is String && Regex("[0-9a-f]{32}").matches(requested) && requested == retained) {
        "The original folder reservation retirement is unconfirmed."
    }
}
