package com.smallthingz.centeral

import android.os.Handler
import android.os.Looper
import android.view.Choreographer
import androidx.activity.ComponentActivity
import androidx.compose.runtime.Recomposer
import androidx.compose.ui.platform.AndroidUiFrameClock
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.createLifecycleAwareWindowRecomposer
import androidx.lifecycle.Lifecycle
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.android.asCoroutineDispatcher
import org.robolectric.Shadows.shadowOf

/** Owns scheduling for this fixture's compositions, including dialogs using their parent context. */
internal class OwnedComposeFixture(
    private val activity: ComponentActivity,
    private val label: String,
) : AutoCloseable {
    private val hosts = mutableListOf<Pair<ComposeView, Recomposer>>()

    /** Install before attaching the host or setting its content. No global dispatcher is reset. */
    fun install(host: ComposeView) {
        check(Looper.myLooper() == Looper.getMainLooper())
        check(!host.isAttachedToWindow && !host.hasComposition && hosts.none { it.first === host })
        // A cached AndroidUiDispatcher can retain scheduled flags after Robolectric clears
        // callbacks between tests. A fresh handler dispatcher and frame clock own this work.
        val context = Handler.createAsync(Looper.getMainLooper()).asCoroutineDispatcher(label) +
            AndroidUiFrameClock(Choreographer.getInstance())
        val recomposer = host.createLifecycleAwareWindowRecomposer(context, activity.lifecycle)
        hosts += host to recomposer
        host.setParentCompositionContext(recomposer)
    }

    fun diagnostics(): String = "$label lifecycle=${activity.lifecycle.currentState}, compositions=" +
        hosts.map { (host, recomposer) ->
            "attached=${host.isAttachedToWindow},hasComposition=${host.hasComposition}," +
                "state=${recomposer.currentState.value},changes=${recomposer.changeCount},pending=${recomposer.hasPendingWork}"
        }

    fun isIdle(): Boolean = hosts.isNotEmpty() && hosts.all {
        it.second.currentState.value == Recomposer.State.Idle && !it.second.hasPendingWork
    }

    /** Call after disposing the host and destroying the Activity; observe its actual lifecycle exit. */
    override fun close() {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (hosts.isEmpty()) return
        check(activity.lifecycle.currentState == Lifecycle.State.DESTROYED) {
            "Owned Activity must be destroyed before composition cleanup: ${diagnostics()}"
        }
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (hosts.any { it.second.currentState.value != Recomposer.State.ShutDown } &&
            System.nanoTime() < deadline) {
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            Thread.sleep(2)
        }
        check(hosts.all { !it.first.hasComposition && it.second.currentState.value == Recomposer.State.ShutDown }) {
            "Owned compositions did not shut down: ${diagnostics()}"
        }
    }
}
