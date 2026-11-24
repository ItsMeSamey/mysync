package com.smallthingz.centeralssh

import org.json.JSONObject
import java.util.concurrent.Executors

/** Retains exact native ownership independently of an Activity or its composition. */
internal object LocalShellServer {
    private class OwnedHost(val generation: Long, val handle: String) {
        var endpoint: ControlledHostEndpoint? = null
        var intentionalStop = false
        var stopped = false
    }
    private val watchers = Executors.newCachedThreadPool()
    @Volatile private var current: OwnedHost? = null

    @Synchronized
    fun start(privateWorkingDir: String, owner: Long, onExit: (Long, String) -> Unit): ControlledHostEndpoint {
        current?.takeIf { it.generation == owner && !it.intentionalStop }?.endpoint?.let { return it }
        stop()
        val result = JSONObject(NativeShellHost.start(privateWorkingDir))
        val handle = result.getString("handle")
        check(Regex("[0-9a-f]{64}").matches(handle)) { "Native shell returned an invalid owner handle" }
        val owned = OwnedHost(owner, handle)
        current = owned
        try {
            val endpoint = result.getJSONObject("endpoint")
            owned.endpoint = ControlledHostEndpoint(endpoint.getInt("port"), endpoint.getString("capability"))
        } catch (failure: Exception) {
            runCatching { stop(owner) }.exceptionOrNull()?.let(failure::addSuppressed)
            throw failure
        }
        watchers.execute {
            val completion = runCatching { NativeShellHost.wait(handle) }
            val unexpected = synchronized(this) {
                if (completion.isSuccess) owned.stopped = true
                if (current !== owned || owned.intentionalStop) false
                else {
                    if (completion.isSuccess) current = null
                    true
                }
            }
            if (unexpected) onExit(owner, completion.exceptionOrNull()?.message ?: "System shell hosting stopped unexpectedly")
        }
        return checkNotNull(owned.endpoint)
    }

    // Foreground release reads ownership without blocking on native cleanup.
    fun hasLiveProcess(): Boolean = current != null

    @Synchronized
    fun stop(owner: Long? = null) {
        val owned = current ?: return
        if (owner != null && owner != owned.generation) return
        owned.intentionalStop = true
        if (!owned.stopped) {
            NativeShellHost.stop(owned.handle)
            owned.stopped = true
        }
        // Successful cleanup is cached locally; native unknown-handle is never treated as success.
        if (current === owned) current = null
    }
}
