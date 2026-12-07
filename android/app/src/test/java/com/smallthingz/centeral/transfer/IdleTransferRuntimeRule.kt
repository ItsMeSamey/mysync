package com.smallthingz.centeral.transfer

import android.app.Application
import android.os.Looper
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import org.junit.rules.TestRule
import org.junit.runner.Description
import org.junit.runners.model.Statement
import org.robolectric.RuntimeEnvironment
import org.robolectric.util.ReflectionHelpers

/** One idle Files fixture. Keep a failed return attached to its original instance and path. */
class IdleTransferRuntimeRule : TestRule, AutoCloseable {
    private val type = FileTransferRuntime::class.java
    private lateinit var app: Application
    private lateinit var path: String
    private var owned: FileTransferRuntime? = null
    private var retirement: CompletableFuture<TransferRuntimeRetirement>? = null

    override fun apply(base: Statement, description: Description): Statement = object : Statement() {
        override fun evaluate() {
            check(owned == null) { "This fixture already owns a transfer runtime" }
            this@IdleTransferRuntimeRule.use {
                it.acquire(RuntimeEnvironment.getApplication())
                base.evaluate()
            }
        }
    }

    internal fun acquire(application: Application): FileTransferRuntime {
        check(Looper.myLooper() === Looper.getMainLooper())
        return synchronized(FileTransferRuntime.Companion) {
            check(owned == null && ReflectionHelpers.getStaticField<Any?>(type, "instance") == null &&
                ReflectionHelpers.getStaticField<String?>(type, "path") == null) { "Previous transfer fixture owner still installed" }
            app = application
            path = app.filesDir.absolutePath
            FileTransferRuntime.get(app).also { owned = it; checkOwner(it) }
        }
    }

    private fun checkOwner(runtime: FileTransferRuntime) {
        check(ReflectionHelpers.getStaticField<Any?>(type, "instance") === runtime &&
            ReflectionHelpers.getStaticField<String?>(type, "path") == path &&
            ReflectionHelpers.getField<Any?>(runtime, "app") === app.applicationContext)
    }

    private fun checkIdle(runtime: FileTransferRuntime) {
        val state = runtime.snapshot()
        check(state.transfer == null && !state.attaching && !state.retiring &&
            ReflectionHelpers.getField<Any?>(runtime, "slot") == null &&
            ReflectionHelpers.getField<Any?>(runtime, "foreground") == null) { "Not an idle Files fixture" }
    }

    override fun close() {
        check(Looper.myLooper() === Looper.getMainLooper())
        val runtime = owned ?: return
        synchronized(FileTransferRuntime.Companion) { checkOwner(runtime) }
        val receipt = retirement ?: run {
            checkIdle(runtime)
            runtime.retire().also { retirement = it }
        }
        val outcome = receipt.get(3, TimeUnit.SECONDS)
        check(outcome.safeForAccountShutdown && outcome.errors.isEmpty()) { "Unresolved retirement: ${outcome.errors}" }
        val coordinator = ReflectionHelpers.getField<ExecutorService>(runtime, "coordinator")
        coordinator.shutdown()
        check(coordinator.awaitTermination(3, TimeUnit.SECONDS)) { "Transfer coordinator must join" }
        synchronized(FileTransferRuntime.Companion) {
            checkOwner(runtime)
            checkIdle(runtime)
            check(ReflectionHelpers.getField<Collection<*>>(runtime, "listeners").isEmpty()) {
                "Dispose the fixture's transfer observers before releasing its runtime"
            }
            ReflectionHelpers.setStaticField(type, "instance", null)
            ReflectionHelpers.setStaticField(type, "path", null)
            owned = null
            retirement = null
        }
    }
}
