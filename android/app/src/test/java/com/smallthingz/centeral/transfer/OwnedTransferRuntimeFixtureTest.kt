package com.smallthingz.centeral.transfer

import android.app.Application
import java.util.concurrent.ExecutorService
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.util.ReflectionHelpers

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class OwnedTransferRuntimeFixtureTest {
    @Test fun rejectedFixtureCannotAdoptOrCloseTheOriginalRuntime() {
        val application = RuntimeEnvironment.getApplication()
        lateinit var coordinator: ExecutorService
        OwnedTransferRuntimeFixture(application).use { original ->
            val runtime = original.acquire()
            coordinator = ReflectionHelpers.getField(runtime, "coordinator")
            OwnedTransferRuntimeFixture(application).use { contender ->
                val failure = assertThrows(IllegalStateException::class.java) { contender.acquire() }
                assertTrue(failure.message.orEmpty().contains("Previous transfer fixture owner"))
            }
            assertSame(runtime, FileTransferRuntime.get(application))
            assertFalse(coordinator.isShutdown)
        }
        assertTrue(coordinator.isTerminated)
        assertNull(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "instance"))
        assertNull(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "path"))
    }

    @Test fun failedBodyRetainsObserverCleanupFailureAndOwnershipUntilObserverCloses() {
        val application = RuntimeEnvironment.getApplication()
        val fixture = OwnedTransferRuntimeFixture(application)
        val runtime = fixture.acquire()
        val coordinator = ReflectionHelpers.getField<ExecutorService>(runtime, "coordinator")
        val observer = runtime.subscribe {}
        try {
            val primary = AssertionError("Owned component assertion failed")
            val reported = assertThrows(AssertionError::class.java) {
                fixture.use { throw primary }
            }
            assertSame(primary, reported)
            assertEquals(1, reported.suppressed.size)
            assertTrue(reported.suppressed.single().message.orEmpty().contains("transfer observers"))
            assertTrue(coordinator.isTerminated)
            assertSame(runtime, FileTransferRuntime.get(application))
            assertEquals(application.filesDir.absolutePath,
                ReflectionHelpers.getStaticField<String>(FileTransferRuntime::class.java, "path"))
        } finally {
            observer.close()
            fixture.close()
        }
        assertNull(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "instance"))
        assertNull(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "path"))
    }
}
