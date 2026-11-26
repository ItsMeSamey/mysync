package com.smallthingz.centeral.transfer

import android.os.Handler
import android.os.Looper
import android.view.Choreographer
import java.time.Duration
import kotlin.coroutines.ContinuationInterceptor
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.launch
import org.robolectric.Shadows.shadowOf
import org.robolectric.shadows.ShadowSystemClock
import org.robolectric.util.ReflectionHelpers
import smallthingz.ui.platform.AndroidUiDispatcher
import smallthingz.ui.runtime.withFrameNanos

/** Advance the window and Kotlin-UI on the same platform clock. The marker bounds each turn
 * even if an input cursor or animation immediately requests another frame.
 */
internal class NativeUiTestFrames {
    private val looper = Looper.getMainLooper()
    private val queue = shadowOf(looper)
    private val handler = Handler.createAsync(looper)
    private val interval = Duration.ofMillis(16)

    fun advance() {
        ShadowSystemClock.advanceBy(interval)
        var reached = false
        val marker = Runnable { reached = true }
        check(handler.post(marker))
        try {
            repeat(1024) {
                if (reached) return
                queue.runOneTask()
            }
            check(reached) { "The Files fixture could not deliver its main-queue frame marker" }
        } finally {
            handler.removeCallbacks(marker)
        }
    }

    fun verifyDispatcher() {
        val context = AndroidUiDispatcher.Main
        val dispatcher = context[ContinuationInterceptor] as AndroidUiDispatcher
        val platform = Choreographer.getInstance()
        check(dispatcher.choreographer === platform)
        var platformFrame = false
        val witness = Choreographer.FrameCallback { platformFrame = true }
        platform.postFrameCallback(witness)
        var first = -1L
        var second = -1L
        val probe = CoroutineScope(context).launch {
            first = withFrameNanos { it }
            second = withFrameNanos { it }
        }
        try {
            repeat(8) { advance() }
            check(platformFrame) { "The Files fixture did not receive a platform vsync" }
            if (!probe.isCompleted) {
                // Robolectric clears Choreographer's queued callbacks between cases. Kotlin-UI's
                // process singleton can still have its scheduled flag set. Re-register its own
                // callback with Android so its queued work receives a real frame.
                val wakeup = ReflectionHelpers.getField<Choreographer.FrameCallback>(dispatcher, "dispatchCallback")
                platform.removeFrameCallback(wakeup)
                platform.postFrameCallback(wakeup)
                repeat(8) { advance() }
            }
            check(probe.isCompleted && !probe.isCancelled && first >= 0 && second > first) {
                "Kotlin-UI did not deliver successive frames before the Files fixture opened its sheet ($first, $second)"
            }
        } finally {
            probe.cancel()
            platform.removeFrameCallback(witness)
        }
    }
}
