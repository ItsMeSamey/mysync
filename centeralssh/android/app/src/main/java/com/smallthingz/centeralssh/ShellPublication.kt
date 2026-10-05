package com.smallthingz.centeralssh

import android.content.Context
import android.os.Handler
import android.os.Looper

internal object ShellPublication {
    private var controller: ShellPublicationController? = null

    @Synchronized
    fun get(context: Context): ShellPublicationController {
        controller?.let { return it }
        val application = context.applicationContext
        val preferences = application.getSharedPreferences("services", Context.MODE_PRIVATE)
        val client = CenteralClient(application.contentResolver)
        val handler = Handler(Looper.getMainLooper())
        fun read(): SavedShell? {
            val id = preferences.getString("id", null) ?: return null
            val name = preferences.getString("name", "Android Shell").orEmpty()
                .let { if (it == "Android SSH") "Android Shell" else it }
            return SavedShell(id, name, preferences.getBoolean("enabled", true))
        }
        fun save(value: SavedShell?) {
            val previous = read()
            fun editor(saved: SavedShell?) = preferences.edit().clear().apply {
                saved?.let { putString("id", it.id); putString("name", it.name); putBoolean("enabled", it.enabled) }
            }
            if (!editor(value).commit()) {
                val failure = IllegalStateException("Could not save the shell configuration")
                if (!editor(previous).commit()) failure.addSuppressed(IllegalStateException("Could not restore the previous shell configuration"))
                throw failure
            }
        }
        return ShellPublicationController(
            read = ::read,
            save = ::save,
            publish = { service ->
                client.publish(PublishedService(service.id, service.name, "127.0.0.1", LocalShellServer.start()))
            },
            stop = { service ->
                val unpublish = runCatching { client.unpublish(service.id) }
                val shutdown = runCatching { LocalShellServer.stop() }
                unpublish.exceptionOrNull()?.let { failure ->
                    shutdown.exceptionOrNull()?.let(failure::addSuppressed)
                    throw failure
                }
                shutdown.getOrThrow()
            },
            dispatch = { action -> handler.post { action() } },
        ).also { controller = it }
    }
}
