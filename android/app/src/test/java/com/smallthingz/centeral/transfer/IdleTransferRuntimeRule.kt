package com.smallthingz.centeral.transfer

import android.app.Application
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import org.junit.rules.ExternalResource
import org.robolectric.RuntimeEnvironment
import org.robolectric.util.ReflectionHelpers

/** Robolectric can reuse a sandbox for different Application files directories. These view tests
 * never start a transfer or foreground service. Retire only the idle runtime this case created.
 */
class IdleTransferRuntimeRule : ExternalResource() {
    private val type = FileTransferRuntime::class.java
    private lateinit var app: Application
    private lateinit var runtime: FileTransferRuntime

    override fun before() {
        app = RuntimeEnvironment.getApplication()
        synchronized(FileTransferRuntime.Companion) {
            check(ReflectionHelpers.getStaticField<Any?>(type, "instance") == null &&
                ReflectionHelpers.getStaticField<String?>(type, "path") == null) {
                "A transfer runtime from an earlier fixture is still installed"
            }
            runtime = FileTransferRuntime.get(app)
        }
    }

    override fun after() {
        fun checkOwner() {
            check(ReflectionHelpers.getStaticField<Any?>(type, "instance") === runtime &&
                ReflectionHelpers.getStaticField<String?>(type, "path") == app.filesDir.absolutePath &&
                ReflectionHelpers.getField<Any?>(runtime, "app") === app)
        }
        synchronized(FileTransferRuntime.Companion) { checkOwner() }
        check(runtime.snapshot().transfer == null && ReflectionHelpers.getField<Any?>(runtime, "foreground") == null)
        check(ReflectionHelpers.getField<Collection<*>>(runtime, "listeners").isEmpty()) {
            "A Files view still owns a transfer subscription after fixture teardown"
        }
        val outcome = runtime.retire().get(3, TimeUnit.SECONDS)
        check(outcome.safeForAccountShutdown && outcome.errors.isEmpty()) {
            "Files fixture retirement did not finish cleanly: ${outcome.errors}"
        }
        val coordinator = ReflectionHelpers.getField<ExecutorService>(runtime, "coordinator")
        coordinator.shutdown()
        check(coordinator.awaitTermination(3, TimeUnit.SECONDS))
        synchronized(FileTransferRuntime.Companion) {
            checkOwner()
            ReflectionHelpers.setStaticField(type, "instance", null)
            ReflectionHelpers.setStaticField(type, "path", null)
        }
    }
}
