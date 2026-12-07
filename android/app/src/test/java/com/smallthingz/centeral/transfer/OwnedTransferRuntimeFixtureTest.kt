package com.smallthingz.centeral.transfer

import android.app.Application
import java.util.concurrent.ExecutorService
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.Description
import org.junit.runner.RunWith
import org.junit.runners.model.Statement
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.util.ReflectionHelpers

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class OwnedTransferRuntimeFixtureTest {
    private val type = FileTransferRuntime::class.java
    private fun evaluate(rule: IdleTransferRuntimeRule, body: () -> Unit) {
        rule.apply(object : Statement() { override fun evaluate() = body() },
            Description.createTestDescription(javaClass, "owned Files fixture")).evaluate()
    }
    private fun instance() = ReflectionHelpers.getStaticField<FileTransferRuntime?>(type, "instance")
    private fun path() = ReflectionHelpers.getStaticField<String?>(type, "path")

    @Test fun rejectedFixtureCannotAdoptOrCloseTheOriginalRuntime() {
        lateinit var coordinator: ExecutorService
        evaluate(IdleTransferRuntimeRule()) {
            val runtime = requireNotNull(instance())
            coordinator = ReflectionHelpers.getField(runtime, "coordinator")
            val failure = assertThrows(IllegalStateException::class.java) {
                evaluate(IdleTransferRuntimeRule()) { fail("contender entered") }
            }
            assertTrue(failure.message.orEmpty().contains("Previous transfer fixture owner"))
            assertSame(runtime, instance())
            assertFalse(coordinator.isShutdown)
        }
        assertTrue(coordinator.isTerminated)
        assertNull(instance())
        assertNull(path())
    }

    @Test fun failedBodyRetainsObserverCleanupFailureAndOwnershipUntilObserverCloses() {
        val application: Application = RuntimeEnvironment.getApplication()
        val rule = IdleTransferRuntimeRule()
        lateinit var runtime: FileTransferRuntime
        lateinit var coordinator: ExecutorService
        var observer: AutoCloseable? = null
        var receipt: Any? = null
        AutoCloseable { try { observer?.close() } finally { rule.close() } }.use {
            val primary = AssertionError("Owned component assertion failed")
            val reported = assertThrows(AssertionError::class.java) {
                evaluate(rule) {
                    runtime = requireNotNull(instance())
                    coordinator = ReflectionHelpers.getField(runtime, "coordinator")
                    observer = runtime.subscribe {}
                    throw primary
                }
            }
            assertSame(primary, reported)
            assertEquals(1, reported.suppressed.size)
            assertTrue(reported.suppressed.single().message.orEmpty().contains("transfer observers"))
            assertTrue(coordinator.isTerminated)
            assertSame(runtime, instance())
            assertEquals(application.filesDir.absolutePath, path())
            receipt = requireNotNull(ReflectionHelpers.getField<Any?>(runtime, "retirement"))
        }
        assertSame(receipt, ReflectionHelpers.getField<Any?>(runtime, "retirement"))
        assertNull(instance())
        assertNull(path())
    }
}
