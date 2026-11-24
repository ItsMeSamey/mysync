package com.smallthingz.centeral.transfer

import android.content.Context
import android.os.Looper
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import org.robolectric.util.ReflectionHelpers

/** Owns the process runtime acquired by one component fixture, including failed UI setup. */
internal class OwnedTransferRuntimeFixture(context: Context) : AutoCloseable {
    private val application = context.applicationContext
    private val profilePath = application.filesDir.absolutePath
    private var owned: FileTransferRuntime? = null

    fun acquire(): FileTransferRuntime {
        checkMainThread()
        return synchronized(FileTransferRuntime.Companion) {
            check(owned == null) { "This fixture already acquired a transfer runtime" }
            check(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "instance") == null &&
                ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "path") == null) {
                "Previous transfer fixture owner must complete its cleanup"
            }
            FileTransferRuntime.get(application).also {
                owned = it
                checkOwner(it)
            }
        }
    }

    override fun close() {
        checkMainThread()
        val runtime = owned ?: return
        synchronized(FileTransferRuntime.Companion) { checkOwner(runtime) }
        check(ReflectionHelpers.getField<Any?>(runtime, "foreground") == null) {
            "The fixture must stop its foreground service before transfer cleanup"
        }
        val outcome = runtime.retire().get(3, TimeUnit.SECONDS)
        check(outcome.safeForAccountShutdown && outcome.errors.isEmpty()) {
            "Transfer fixture retirement remains unresolved: $outcome"
        }
        val coordinator = ReflectionHelpers.getField<ExecutorService>(runtime, "coordinator")
        coordinator.shutdown()
        check(coordinator.awaitTermination(3, TimeUnit.SECONDS)) { "Transfer coordinator must join" }
        synchronized(FileTransferRuntime.Companion) {
            checkOwner(runtime)
            val snapshot = runtime.snapshot()
            check(snapshot.transfer == null && !snapshot.attaching && !snapshot.retiring &&
                ReflectionHelpers.getField<Any?>(runtime, "slot") == null &&
                ReflectionHelpers.getField<Any?>(runtime, "foreground") == null) {
                "Transfer fixture still owns active work"
            }
            check(ReflectionHelpers.getField<Collection<*>>(runtime, "listeners").isEmpty()) {
                "Dispose the fixture's transfer observers before releasing its runtime"
            }
            ReflectionHelpers.setStaticField(FileTransferRuntime::class.java, "instance", null)
            ReflectionHelpers.setStaticField(FileTransferRuntime::class.java, "path", null)
            owned = null
        }
    }

    private fun checkOwner(runtime: FileTransferRuntime) {
        check(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "instance") === runtime &&
            ReflectionHelpers.getStaticField<String?>(FileTransferRuntime::class.java, "path") == profilePath) {
            "Transfer fixture ownership changed"
        }
    }

    private fun checkMainThread() {
        check(Looper.myLooper() == Looper.getMainLooper()) { "Transfer fixture ownership requires the main thread" }
    }
}
